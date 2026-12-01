#!/usr/bin/env bash
# Builds every target Ciel bundles and publishes them in dist/ with a manifest.
# Usage: agent-build scripts/release.sh <phase>
# Everything is built in a temp folder under target/ and renamed into place, so dist/ never
# holds a half-written file: dist/release/ is swapped whole, then dist/cielr is replaced.
set -euo pipefail

phase="${1:?usage: scripts/release.sh <phase>}"
[[ "$phase" =~ ^[0-9]+$ ]] || { echo "release: phase must be a number" >&2; exit 1; }

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
export PATH="$HOME/.cargo/bin:$PATH"

# Rust target, Ciel's platform name, file name.
targets=(
  "x86_64-unknown-linux-musl linux-x64 cielr"
  "x86_64-pc-windows-gnu win32-x64 cielr.exe"
)

mkdir -p target dist
tmp="$(mktemp -d "$root/target/release.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

for entry in "${targets[@]}"; do
  read -r triple platform file <<<"$entry"
  cargo build --release --locked --target "$triple"
  mkdir -p "$tmp/release/$platform"
  cp "target/$triple/release/$file" "$tmp/release/$platform/$file"
done
cp "$tmp/release/linux-x64/cielr" "$tmp/cielr"

version="$("$tmp/cielr" --version | awk '{ print $2 }')"
wire_version="$(tr -d "[:space:]" 2>/dev/null <reference/wire/VERSION || echo 1)"
commit="$(git rev-parse HEAD)"
[[ -z "$(git status --porcelain)" ]] || echo "release: the working tree has changes that commit $commit does not hold" >&2

files=""
for entry in "${targets[@]}"; do
  read -r triple platform file <<<"$entry"
  sha="$(sha256sum "$tmp/release/$platform/$file" | awk '{ print $1 }')"
  files+="${files:+,}
    { \"platform\": \"$platform\", \"path\": \"$platform/$file\", \"sha256\": \"$sha\" }"
done
cat >"$tmp/release/manifest.json" <<JSON
{
  "version": "$version",
  "wireVersion": $wire_version,
  "commit": "$commit",
  "phase": $phase,
  "files": [$files
  ]
}
JSON

if [[ -d dist/release ]]; then
  mv --exchange --no-target-directory "$tmp/release" dist/release
else
  mv "$tmp/release" dist/release
fi
mv -f "$tmp/cielr" dist/cielr
echo "release: dist/ holds cielr $version, phase $phase, commit $commit"
