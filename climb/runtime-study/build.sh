#!/usr/bin/env bash
# build.sh <out folder>: 1 static binary per runtime. Run it through agent-build.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/cielr-climb/runtime-study}"
cd "$(dirname "$0")"
mkdir -p "$1"
[[ -n ${STEP:-} ]] && { cargo build --release --target x86_64-unknown-linux-musl --bin step; cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/step" "$1/step"; }
for rt in ${RTS:-today tuned own smol}; do
  cargo build --release --target x86_64-unknown-linux-musl --features "$rt" --bin runtime-study
  cp "$CARGO_TARGET_DIR/x86_64-unknown-linux-musl/release/runtime-study" "$1/$rt"
done
