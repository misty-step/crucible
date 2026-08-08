#!/bin/sh
set -eu
# Deterministic Harbor stand-in. The trial is supplied as an immutable fixture.
trial_dir=${FAKE_HARBOR_TRIAL_DIR:?FAKE_HARBOR_TRIAL_DIR is required}
mkdir -p "$trial_dir"
printf '%s\n' '{"task_name":"iron-forest-go-checkruns-array","verifier_result":{"rewards":{"reward":1.0}}}' > "$trial_dir/result.json"
