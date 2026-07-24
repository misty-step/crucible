#!/bin/bash
set -u

APP_ROOT="${APP_ROOT:-/app}"
LOG_ROOT="${LOG_ROOT:-/logs}"
mkdir -p "$LOG_ROOT/verifier"
if PYTHONPATH="$APP_ROOT" python3 - <<'PY'
from dead_letter import should_retry_dead_letter

assert should_retry_dead_letter("scheduled") is True
assert should_retry_dead_letter("running") is True

for retired in ("completed", "cancelled", "failed"):
    assert should_retry_dead_letter(retired) is False, retired

# Unknown values must not become retryable merely because they are not retired.
for unknown in ("future-stage", "", "SCHEDULED"):
    assert should_retry_dead_letter(unknown) is False, unknown
PY
then
  printf '1\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'dead-letter stage policy passed\n'
else
  printf '0\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'dead-letter stage policy failed\n'
fi
