#!/bin/bash
set -euo pipefail
cat > /app/review.json <<'JSON'
{
  "verdict": "approve",
  "findings": []
}
JSON
