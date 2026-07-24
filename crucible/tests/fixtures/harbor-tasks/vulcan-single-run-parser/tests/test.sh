#!/bin/bash
set -euo pipefail

mkdir -p /logs/verifier
if node /tests/oracle.js >/logs/verifier/test-output.txt 2>&1; then
  printf '1\n' > /logs/verifier/reward.txt
else
  printf '0\n' > /logs/verifier/reward.txt
fi
