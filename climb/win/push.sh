#!/bin/bash
# push.sh "<binaries>|<command>"...: 1 job for each, 2 at a time.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
{ cat <<'Y'
name: windows lab
on: { push: { branches: ["climb/windows-lab"] } }
permissions: { contents: read, actions: read }
env: { GH_TOKEN: "${{ github.token }}", PYTHONUTF8: 1, PYTHONUNBUFFERED: 1 }
jobs:
  play:
    runs-on: windows-2025
    timeout-minutes: 340
    strategy:
      fail-fast: false
      max-parallel: 1
      matrix:
        include:
Y
n=0; for j in "$@"; do n=$((n+1)); echo "          - { n: $n, binaries: \"${j%%|*}\", run: \"${j#*|}\" }"; done
cat <<'Y'
    defaults: { run: { shell: bash } }
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with: { persist-credentials: false }
      - run: |
          bash climb/win/fetch.sh ${{ matrix.binaries }}
          python --version; nproc
          powershell -c 'Get-MpComputerStatus | select RealTimeProtectionEnabled,AntivirusEnabled,AMRunningMode | fl; Get-CimInstance Win32_Processor | select Name,NumberOfCores,NumberOfLogicalProcessors | fl; (Get-CimInstance Win32_OperatingSystem).Version'
      - run: |
          set -o pipefail
          ${{ matrix.run }}
      - if: always()
        uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2
        with: { name: "out${{ matrix.n }}", path: "out*", retention-days: 7 }
Y
} > .github/workflows/windows.yml
git add -A; git commit -qm "Play: ${MSG:-$*}

Co-Authored-By: Claude Code <noreply@anthropic.com>"; git push -q origin climb/windows-lab 2>&1 | grep -v '^remote' || true
sha=$(git rev-parse HEAD); for i in $(seq 20); do id=$(gh run list -R ashx-j/cielr -c $sha --limit 1 --json databaseId -q '.[].databaseId'); [ -n "$id" ] && break; sleep 6; done; echo $id
