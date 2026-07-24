#!/bin/bash
set -euo pipefail
cat > /app/review.json <<'JSON'
{
  "verdict": "request_changes",
  "findings": [
    {
      "id": "RACE-001",
      "category": "concurrency",
      "file": "src/worker.py",
      "line": 6,
      "description": "Replacing the atomic claim with peek creates a race: concurrent workers can observe and handle the same item before either deletion, causing duplicate processing."
    }
  ]
}
JSON
