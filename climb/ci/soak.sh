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
soak() { echo "soak.py $*" >&2; python3 climb/soak.py "$1" "${all[@]}" --out "$out" --root "$RUNNER_TEMP" "${@:2}" || echo "FAILED: $* ($?)" | tee -a "failed-$part.txt"; }
huge() { echo "$1" | sudo tee /sys/kernel/mm/transparent_hugepage/enabled >/dev/null; cat /sys/kernel/mm/transparent_hugepage/enabled; }
ca=$(python3 climb/soak.py certs)
case $part in
  win) certutil.exe -addstore -f Root "$ca" >/dev/null; soak win ;;
  life-*) # life-<seed>-<turns>-<huge pages>
    IFS=- read -r _ seed turns pages <<<"$part"; huge "$pages"; soak life --seed "$seed" --turns "$turns" ;;
  heavy-*) # heavy-<seed>-<turns>, with a compaction, a fork or a resume in every 3rd turn
    IFS=- read -r _ seed turns <<<"$part"; soak life --heavy --seed "$seed" --turns "$turns" ;;
  t-*|s-*) # t-<scenario of trouble.py>[+<another>...][-<seed>], or s- to talk with cielR over sockets
    touch "$out"; IFS=- read -r how scenarios seed <<<"$part"; [ "$how" = t ] || all+=(--socket)
    for scenario in ${scenarios//+/ }; do
      who=(); case $scenario in network|cold|disk|hang|sleep|clock|names) who=(sudo) ;; esac; [ "$scenario" != hang ] || sudo apt-get install -y dmsetup >/dev/null
      timeout 3300 "${who[@]}" python3 climb/trouble.py "$scenario" "${all[@]}" --out "$out" --seed "${seed:-1}" --root "$RUNNER_TEMP" || echo "FAILED: $scenario ($?)" | tee -a "failed-$part.txt"
    done
    python3 climb/trouble.py table "$out" | tee "out-$part.txt"; [ ! -e "failed-$part.txt" ]; exit ;;
  peak) sudo apt-get install -y strace >/dev/null
    for kind in images text blocks edits; do soak peak --kind $kind; soak peak --kind $kind --leave; done
    for kind in images edits; do soak peak --kind $kind --leave --strace; done ;;
  speed*) sudo apt-get install -y strace >/dev/null; [ "$part" = speed ] || huge "${part#speed-}"
    soak burst --turns 8
    for kind in mixed grep find read usual; do soak wide --kind $kind --turns 60; soak wide --kind $kind --turns 60 --serial; done
    for n in 1 2 3 4; do soak wide --kind "$n greps" --turns 60; done
    soak wide --kind mixed --turns 20 --strace; soak wide --kind usual --turns 20 --strace ;;
  cost*) grep -m1 "model name" /proc/cpuinfo; soak cost --turns 100 --seed "$part" ;; # cost[-<seed>]
  why-cost) # where small turns spend their time and their page faults, in builds with symbols
    eval "$(sed -n 's/^  \(ZIG_[A-Z0-9]*\): /\1=/p' <(curl -fsSL https://raw.githubusercontent.com/ashx-j/cielr/main/.github/workflows/ci.yml))"
    curl -fsSL --retry 5 -o "$RUNNER_TEMP/zig.tar.xz" "https://ziglang.org/download/$ZIG_VERSION/zig-x86_64-linux-$ZIG_VERSION.tar.xz"
    echo "$ZIG_SHA256  $RUNNER_TEMP/zig.tar.xz" | sha256sum -c
    mkdir -p "$RUNNER_TEMP/zig"; tar -xf "$RUNNER_TEMP/zig.tar.xz" -C "$RUNNER_TEMP/zig" --strip-components 1
    sudo apt-get update >/dev/null; sudo apt-get install -y linux-tools-common "linux-tools-$(uname -r)" >/dev/null
    for b in $binaries; do
      l=${b%%=*} id=${b#*=}; sha=$(gh run view "${id%%/*}" -R ashx-j/cielr --json headSha -q .headSha)
      git init -q "$RUNNER_TEMP/$l"; git -C "$RUNNER_TEMP/$l" fetch -q --depth 1 https://github.com/ashx-j/cielr "$sha"; git -C "$RUNNER_TEMP/$l" checkout -q FETCH_HEAD
      (cd "$RUNNER_TEMP/$l"; rustup toolchain install >/dev/null; ZIG=$RUNNER_TEMP/zig/zig CARGO_PROFILE_RELEASE_STRIP=none cargo build -q --release --config 'target.x86_64-unknown-linux-musl.rustflags=["-Cforce-frame-pointers=yes"]' --target x86_64-unknown-linux-musl)
      cp "$RUNNER_TEMP/$l/target/x86_64-unknown-linux-musl/release/cielr" "bin/$l"
    done
    for kind in "answer, 200 KB" "1 read, 200 KB"; do
      soak cost --kind "$kind" --turns 150 --perf "$RUNNER_TEMP/perf"
      for event in cpu-clock page-faults; do for b in $binaries; do
        l=${b%%=*}; echo "#### $kind, $event"; sudo perf script -i "$RUNNER_TEMP/perf-$event-$l" --no-inline -F comm,tid,event,ip,sym 2>/dev/null | python3 climb/stacks.py "$l" 150
      done; done >> profile-why-cost.txt
      sudo rm -f "$RUNNER_TEMP"/perf-*
    done ;;
  why) # profiles `wide` in builds with symbols of the commits that the binaries are from
    eval "$(sed -n 's/^  \(ZIG_[A-Z0-9]*\): /\1=/p' <(curl -fsSL https://raw.githubusercontent.com/ashx-j/cielr/main/.github/workflows/ci.yml))"
    curl -fsSL --retry 5 -o "$RUNNER_TEMP/zig.tar.xz" "https://ziglang.org/download/$ZIG_VERSION/zig-x86_64-linux-$ZIG_VERSION.tar.xz"
    echo "$ZIG_SHA256  $RUNNER_TEMP/zig.tar.xz" | sha256sum -c
    mkdir -p "$RUNNER_TEMP/zig"; tar -xf "$RUNNER_TEMP/zig.tar.xz" -C "$RUNNER_TEMP/zig" --strip-components 1
    sudo apt-get update >/dev/null; sudo apt-get install -y linux-tools-common "linux-tools-$(uname -r)" >/dev/null
    for b in $binaries; do
      l=${b%%=*} id=${b#*=}; sha=$(gh run view "${id%%/*}" -R ashx-j/cielr --json headSha -q .headSha)
      git init -q "$RUNNER_TEMP/$l"; git -C "$RUNNER_TEMP/$l" fetch -q --depth 1 https://github.com/ashx-j/cielr "$sha"; git -C "$RUNNER_TEMP/$l" checkout -q FETCH_HEAD
      (cd "$RUNNER_TEMP/$l"; rustup toolchain install >/dev/null; ZIG=$RUNNER_TEMP/zig/zig CARGO_PROFILE_RELEASE_STRIP=none cargo build -q --release --target x86_64-unknown-linux-musl)
      cp "$RUNNER_TEMP/$l/target/x86_64-unknown-linux-musl/release/cielr" "bin/$l"
    done
    for kind in grep find; do
      soak wide --kind $kind --turns 60 --perf "$RUNNER_TEMP/perf-$kind"
      for b in $binaries; do
        l=${b%%=*}; echo "== $kind $l"
        sudo perf report -i "$RUNNER_TEMP/perf-$kind-$l" --no-children -g none --sort sym --stdio 2>/dev/null | grep -v '^#' | grep . | awk "NR<=45"
        echo "-- by program and kernel"; sudo perf report -i "$RUNNER_TEMP/perf-$kind-$l" --no-children -g none --sort dso --stdio 2>/dev/null | grep -v '^#' | grep . | awk "NR<=5"
      done >> profile-why.txt
    done ;;
  pages-*) huge "${part#pages-}"; soak pages
    for n in 1 2 3 4; do soak wide --kind "$n greps" --turns 60; done ;;
  sockets) soak burst --turns 15 --socket; soak burst --turns 15 ;;  # the 1st half as Node gives them, the 2nd pipes
  huge-*) huge "$(cut -d- -f2 <<<"$part")"; soak huge --turns 20 --seed "$part"; python3 climb/huge.py "$out" | tee "out-$part.txt"; [ ! -e "failed-$part.txt" ]; exit ;; # huge-<always, madvise or never>[-<seed>]
  deep) huge never; soak deep; cat "$out"; [ ! -e "failed-$part.txt" ]; exit ;;
  many-*) huge "${part#many-}"; soak many ;;
  crowd*) [ "$part" = crowd ] || huge "${part#crowd-}"
    for seed in 1 2; do sudo LAB_CLIENT="${LAB_CLIENT-t3-code}" python3 climb/soak.py crowd "${all[@]}" --out "$out" --seed $seed --turns 300 --root "$RUNNER_TEMP" --limits 400,200,150,120,100,80,65,50,40,30 || echo "FAILED: crowd" | tee -a "failed-$part.txt"; done ;;
  squeeze) for seed in 11 12 13 14 15 16 17 18; do sudo LAB_CLIENT="${LAB_CLIENT-t3-code}" python3 climb/soak.py crowd "${all[@]}" --out "$out" --seed $seed --turns 300 --root "$RUNNER_TEMP" --limits 45,40,35 || echo "FAILED: squeeze" | tee -a "failed-$part.txt"; done ;;  # where the first of 20 threads die
  claude*) [ "$part" = claude ] || huge "${part#claude-}"
    curl -fsSL https://claude.ai/install.sh | bash -s 2.1.322
    CLAUDE=$(readlink -f ~/.local/bin/claude); export CLAUDE; for seed in 1 2 3; do soak claude --turns 100 --seed $seed; done ;;
esac
python3 climb/soak.py table "$out" | tee "out-$part.txt"
[ ! -e "failed-$part.txt" ]
