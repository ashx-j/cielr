#!/bin/bash
# ws.sh <binary>: whether a WebSocket's requests are the whole ones, and what happens when it breaks. The binary's name starts with ws.
set -euo pipefail
for play in turn "turn --real" "long --turns 14" fleet; do echo "$play: $(timeout 200 python3 climb/lab.py "$1" $play --check)"; done
timeout 100 python3 climb/ws.py bin/new
timeout 200 python3 climb/ws.py "$1"
