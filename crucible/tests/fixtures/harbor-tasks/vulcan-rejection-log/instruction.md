Update `/app/src/webhook.js` to add structured, machine-readable rejection logging to the existing webhook acceptance gate.

Keep the exported `acceptWebhook(request)` result for accepted and rejected requests unchanged. Add an optional second argument, `logger`, with a `warn(entry)` method. Every rejection must emit exactly one plain object to `logger.warn` with this shape:

- `event`: `webhook_rejected`
- `reason`: the same rejection reason returned by the gate (`invalid_signature`, `malformed_payload`, or `unknown_event_type`)
- `status`: the returned HTTP-like status number
- `event_id`: the request event id when it is a string, otherwise `null`

Accepted requests must not emit a warning. Do not add dependencies or change the accepted event types or response fields. Run the provided tests when finished; make code changes rather than writing an explanation.
