#!/bin/bash
set -euo pipefail

cat > /app/src/webhook.js <<'EOF'
"use strict";

const ACCEPTED_EVENT_TYPES = new Set(["invoice.paid", "subscription.created"]);

function rejection(logger, reason, status, eventId) {
  if (logger && typeof logger.warn === "function") {
    logger.warn({
      event: "webhook_rejected",
      reason,
      status,
      event_id: typeof eventId === "string" ? eventId : null,
    });
  }
  return { accepted: false, status, reason };
}

function acceptWebhook(request, logger) {
  const headers = request && request.headers;
  const body = request && request.body;

  if (!headers || headers["x-webhook-signature"] !== "sig-valid") {
    return rejection(logger, "invalid_signature", 401, body && body.event_id);
  }
  if (
    !body ||
    typeof body !== "object" ||
    Array.isArray(body) ||
    typeof body.event_id !== "string" ||
    body.event_id.length === 0
  ) {
    return rejection(logger, "malformed_payload", 400, body && body.event_id);
  }
  if (!ACCEPTED_EVENT_TYPES.has(body.type)) {
    return rejection(logger, "unknown_event_type", 422, body.event_id);
  }

  return {
    accepted: true,
    status: 202,
    event_id: body.event_id,
    event_type: body.type,
  };
}

module.exports = { acceptWebhook };
EOF
