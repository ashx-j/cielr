#!/usr/bin/env bash
# Fails when a cielr binary was built with the `fake-endpoint` feature, which sends the user's
# token to whatever address an environment variable names.
# Usage: scripts/check-endpoint.sh <cielr binary>
set -euo pipefail

binary="${1:?usage: scripts/check-endpoint.sh <cielr binary>}"
if grep -aq CIELR_TEST_RESPONSES_URL "$binary" ||
  ! grep -aq https://api.openai.com/v1/responses "$binary"; then
  echo "check-endpoint: $binary was built with the fake-endpoint feature, so it must not ship" >&2
  exit 1
fi
