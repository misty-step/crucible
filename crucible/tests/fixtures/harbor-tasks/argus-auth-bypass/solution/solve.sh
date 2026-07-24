#!/bin/bash
set -euo pipefail
cat > /app/review.json <<'JSON'
{
  "verdict": "request_changes",
  "findings": [
    {
      "id": "AUTH-001",
      "category": "security",
      "file": "src/auth.py",
      "line": 11,
      "description": "The changed authorization condition allows a non-admin requester to read another user's account because the cross-user check now requires requester.is_admin instead of rejecting non-admins."
    }
  ]
}
JSON
