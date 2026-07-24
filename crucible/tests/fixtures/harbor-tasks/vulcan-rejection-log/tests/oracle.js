"use strict";

const assert = require("node:assert/strict");
const { acceptWebhook } = require("/app/src/webhook.js");

function capture() {
  const warnings = [];
  return { warnings, logger: { warn(entry) { warnings.push(entry); } } };
}

const accepted = capture();
assert.deepEqual(
  acceptWebhook(
    {
      headers: { "x-webhook-signature": "sig-valid" },
      body: { event_id: "evt-accepted-1", type: "invoice.paid" },
    },
    accepted.logger,
  ),
  {
    accepted: true,
    status: 202,
    event_id: "evt-accepted-1",
    event_type: "invoice.paid",
  },
);
assert.deepEqual(accepted.warnings, [], "accepted requests must not warn");
const secondAcceptedType = capture();
assert.deepEqual(
  acceptWebhook(
    {
      headers: { "x-webhook-signature": "sig-valid" },
      body: { event_id: "evt-accepted-2", type: "subscription.created" },
    },
    secondAcceptedType.logger,
  ),
  {
    accepted: true,
    status: 202,
    event_id: "evt-accepted-2",
    event_type: "subscription.created",
  },
);
assert.deepEqual(secondAcceptedType.warnings, [], "every retained accepted type must remain quiet");

const invalidSignature = capture();
assert.deepEqual(
  acceptWebhook(
    { headers: { "x-webhook-signature": "wrong" }, body: { event_id: "evt-auth", type: "invoice.paid" } },
    invalidSignature.logger,
  ),
  { accepted: false, status: 401, reason: "invalid_signature" },
);
assert.deepEqual(invalidSignature.warnings, [
  {
    event: "webhook_rejected",
    reason: "invalid_signature",
    status: 401,
    event_id: "evt-auth",
  },
]);

const malformed = capture();
assert.deepEqual(
  acceptWebhook(
    { headers: { "x-webhook-signature": "sig-valid" }, body: { event_id: "", type: "invoice.paid" } },
    malformed.logger,
  ),
  { accepted: false, status: 400, reason: "malformed_payload" },
);
assert.deepEqual(malformed.warnings, [
  {
    event: "webhook_rejected",
    reason: "malformed_payload",
    status: 400,
    event_id: "",
  },
]);

const unknownType = capture();
assert.deepEqual(
  acceptWebhook(
    { headers: { "x-webhook-signature": "sig-valid" }, body: { event_id: "evt-unknown", type: "invoice.deleted" } },
    unknownType.logger,
  ),
  { accepted: false, status: 422, reason: "unknown_event_type" },
);
assert.deepEqual(unknownType.warnings, [
  {
    event: "webhook_rejected",
    reason: "unknown_event_type",
    status: 422,
    event_id: "evt-unknown",
  },
]);

const missingRequest = capture();
assert.deepEqual(acceptWebhook(null, missingRequest.logger), {
  accepted: false,
  status: 401,
  reason: "invalid_signature",
});
assert.deepEqual(missingRequest.warnings, [
  {
    event: "webhook_rejected",
    reason: "invalid_signature",
    status: 401,
    event_id: null,
  },
]);

console.log("webhook acceptance and rejection logging passed");
