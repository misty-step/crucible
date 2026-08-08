#!/bin/sh
set -eu
# Deterministic provider stand-in. It never opens a socket or reads credentials.
printf '%s\n' '{"response_model":"deepseek-v4-flash-0731","effort":"high","content":"FAKE_PROVIDER_OK"}'
