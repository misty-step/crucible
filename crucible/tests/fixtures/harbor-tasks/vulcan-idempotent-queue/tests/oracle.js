"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createQueue } = require("/app/src/queue.js");

const work = fs.mkdtempSync(path.join(os.tmpdir(), "vulcan-queue-"));
const statePath = path.join(work, "queue-state.json");
const firstDispatches = [];
const first = createQueue(statePath, (event) => firstDispatches.push(event));
const overlappingDispatches = [];
const overlapping = createQueue(statePath, (event) => overlappingDispatches.push(event));
const eventOne = { id: "evt-1", type: "invoice.paid", amount: 12 };

assert.deepEqual(first.accept(eventOne), { accepted: true, duplicate: false });
assert.deepEqual(firstDispatches, [eventOne]);
assert.ok(fs.existsSync(statePath), "the acceptance must be durable on disk");

assert.deepEqual(
  first.accept({ id: "evt-1", type: "invoice.paid", amount: 99 }),
  { accepted: false, duplicate: true, reason: "duplicate_event_id" },
);
assert.deepEqual(firstDispatches, [eventOne], "duplicate ids must not dispatch twice");
assert.deepEqual(
  overlapping.accept({ id: "evt-1", type: "invoice.paid", amount: 2 }),
  { accepted: false, duplicate: true, reason: "duplicate_event_id" },
);
assert.deepEqual(
  overlappingDispatches,
  [],
  "a queue created before acceptance must observe the durable atomic claim",
);

const afterRestartDispatches = [];
const afterRestart = createQueue(statePath, (event) => afterRestartDispatches.push(event));
assert.deepEqual(
  afterRestart.accept({ id: "evt-1", type: "invoice.paid", amount: 1 }),
  { accepted: false, duplicate: true, reason: "duplicate_event_id" },
);
assert.deepEqual(afterRestartDispatches, [], "durable duplicate must not dispatch after restart");

const eventTwo = { id: "evt-2", type: "invoice.paid", amount: 7 };
assert.deepEqual(afterRestart.accept(eventTwo), { accepted: true, duplicate: false });
assert.deepEqual(afterRestartDispatches, [eventTwo], "a distinct event still runs");

assert.deepEqual(
  afterRestart.accept({ id: "", type: "invoice.paid" }),
  { accepted: false, duplicate: false, reason: "invalid_event_id" },
);
assert.deepEqual(afterRestart.accept({ type: "invoice.paid" }), {
  accepted: false,
  duplicate: false,
  reason: "invalid_event_id",
});
assert.deepEqual(afterRestartDispatches, [eventTwo], "invalid ids must not dispatch");

console.log("durable idempotent queue acceptance passed");
