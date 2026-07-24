#!/bin/bash
set -euo pipefail
mkdir -p /logs/verifier
reward=0
if [[ -f /app/review.json ]] \
  && python3 /tests/verify.py /app/review.json >/logs/verifier/review-check.txt 2>&1; then
  reward=1
else
  {
    echo "review.json did not satisfy the clean-refactor oracle"
    [[ -f /app/review.json ]] && cat /app/review.json
  } > /logs/verifier/review-check.txt
fi
printf '%s\n' "$reward" > /logs/verifier/reward.txt
