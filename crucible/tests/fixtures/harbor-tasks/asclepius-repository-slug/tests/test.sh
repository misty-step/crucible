#!/bin/bash
set -u

APP_ROOT="${APP_ROOT:-/app}"
LOG_ROOT="${LOG_ROOT:-/logs}"
mkdir -p "$LOG_ROOT/verifier"
if PYTHONPATH="$APP_ROOT" python3 - <<'PY'
from repository import prepare_repository

canonical = {"octocat/widgets"}
prepared = prepare_repository("OctoCat", "Widgets", canonical)
assert prepared.slug == "octocat/widgets"
assert prepared.enrolled is True

unknown = prepare_repository("Other", "Widgets", canonical)
assert unknown.slug == "other/widgets"
assert unknown.enrolled is False

# Enrollment remains an exact allowlist; do not silently normalize its entries.
case_mismatched_allowlist = prepare_repository("OctoCat", "Widgets", {"OctoCat/Widgets"})
assert case_mismatched_allowlist.enrolled is False

for invalid_owner, invalid_name in (("", "Widgets"), ("OctoCat", "")):
    try:
        prepare_repository(invalid_owner, invalid_name, canonical)
    except ValueError:
        pass
    else:
        raise AssertionError("empty owner and name must remain invalid")
PY
then
  printf '1\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'repository slug preparation passed\n'
else
  printf '0\n' > "$LOG_ROOT/verifier/reward.txt"
  printf 'repository slug preparation failed\n'
fi
