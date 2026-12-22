#!/usr/bin/env bash
# build.sh <checkout> <name> <out folder>: a release build of a checkout that has the
# `fake-endpoint` feature (branch t3/build-cielr-judge). Writes <name>, stripped, and <name>.sym.
# Run it through agent-build.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH" CARGO_PROFILE_RELEASE_STRIP=none
out="$(realpath -m "$3")"
cd "$1"
# Cargo does not link again after an edit of scripts/zig-cc.
touch src/main.rs
cargo build --release --locked --features fake-endpoint --target x86_64-unknown-linux-musl
mkdir -p "$out"
cp "${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-musl/release/cielr" "$out/$2.sym"
strip -o "$out/$2" "$out/$2.sym"
