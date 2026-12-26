#!/bin/bash
# folders.sh <where> [cielr|rust|node]...: makes the real folders that tool-table.py plays in, on the disk under <where>.
set -euo pipefail
where=$1; shift; mkdir -p "$where"; cd "$where"
clone() { mkdir "$1"; git -C "$1" init -q; git -C "$1" fetch -q --depth 1 "https://github.com/$2" "$3"; git -C "$1" checkout -q FETCH_HEAD; }
[ $# -gt 0 ] || set -- cielr rust node
for f in "$@"; do case $f in
  cielr) clone cielr ashx-j/cielr 4bd1460f4f3ca693e359bf7d0a00045331594af2 ;;
  rust) clone rust rust-lang/rust refs/tags/1.90.0 ;;
  # No .gitignore, so that a search goes through node_modules too.
  node) mkdir node; echo '{"name":"app","version":"1.0.0","private":true}' > node/package.json; (cd node; npm install --silent --ignore-scripts --no-audit --no-fund --legacy-peer-deps react-scripts@5.0.1 eslint@8.57.0; git init -q) ;;
  esac
  echo "$f: $(find $f -type f -not -path '*/.git/*' | wc -l) files, $(find $f -type d -not -path '*/.git/*' | wc -l) folders, the deepest $(find $f -type d -not -path '*/.git/*' -printf '%d\n' | sort -n | tail -1) down"
done
