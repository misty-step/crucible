Repair `/app/src/queue.js` so queue acceptance is durable and idempotent across process restarts.

Export `createQueue(statePath, dispatch)`. `dispatch(event)` is called only when an event is accepted. `queue.accept(event)` must return exactly `{accepted: true, duplicate: false}` for the first valid event id, persist that id under `statePath`, and dispatch the event. A later event with the same string `event.id` must return exactly `{accepted: false, duplicate: true, reason: "duplicate_event_id"}` without dispatching, including when a new queue is created with the same state path. Distinct non-empty string ids must each be accepted and dispatched. An empty or non-string id must return exactly `{accepted: false, duplicate: false, reason: "invalid_event_id"}` without dispatching.

Use only Node built-ins and keep the existing module API. Do not write an explanation; make the code change and run the tests.
