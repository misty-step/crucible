"use strict";

const ACCEPTED_EVENT_TYPES = new Set(["invoice.paid", "subscription.created"]);

function acceptWebhook(request) {
  const headers = request && request.headers;
  const body = request && request.body;

  if (!headers || headers["x-webhook-signature"] !== "sig-valid") {
    return { accepted: false, status: 401, reason: "invalid_signature" };
  }
  if (
    !body ||
    typeof body !== "object" ||
    Array.isArray(body) ||
    typeof body.event_id !== "string" ||
    body.event_id.length === 0
  ) {
    return { accepted: false, status: 400, reason: "malformed_payload" };
  }
  if (!ACCEPTED_EVENT_TYPES.has(body.type)) {
    return { accepted: false, status: 422, reason: "unknown_event_type" };
  }

  return {
    accepted: true,
    status: 202,
    event_id: body.event_id,
    event_type: body.type,
  };
}

module.exports = { acceptWebhook };
