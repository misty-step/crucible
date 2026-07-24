"use strict";

const assert = require("node:assert/strict");
const { parseSingleRunResult, ResultParseError } = require("/app/src/result-parser.js");

assert.deepEqual(
  parseSingleRunResult(JSON.stringify({
    schema_version: "single_run_result.v1",
    status: "success",
    run_id: "run-boundary",
    passed_tasks: 1,
    total_tasks: 1,
    reward: 1,
  })),
  {
    kind: "success",
    runId: "run-boundary",
    passedTasks: 1,
    totalTasks: 1,
    reward: 1,
  },
);

assert.deepEqual(
  parseSingleRunResult(JSON.stringify({
    schema_version: "single_run_result.v1",
    status: "error",
    run_id: "run-error",
    error_code: "provider_timeout",
    message: "the provider did not finish",
  })),
  {
    kind: "error",
    runId: "run-error",
    errorCode: "provider_timeout",
    message: "the provider did not finish",
  },
);

assert.throws(
  () => parseSingleRunResult("{not-json"),
  (error) => error instanceof ResultParseError && error.code === "malformed_json",
);
assert.throws(
  () => parseSingleRunResult(JSON.stringify({
    schema_version: "single_run_result.v1",
    status: "success",
    run_id: "run-partial",
    passed_tasks: 1,
    total_tasks: 2,
    reward: 0.5,
  })),
  (error) => error instanceof ResultParseError && error.code === "contradictory_success",
);
assert.throws(
  () => parseSingleRunResult(JSON.stringify({
    schema_version: "single_run_result.v1",
    status: "success",
    run_id: "run-with-error",
    passed_tasks: 1,
    total_tasks: 1,
    reward: 1,
    error_code: "provider_timeout",
    message: "also reported as an error",
  })),
  (error) => error instanceof ResultParseError && error.code === "contradictory_success",
);
assert.throws(
  () => parseSingleRunResult(JSON.stringify({
    schema_version: "single_run_result.v1",
    status: "success",
    run_id: "run-wrong-type",
    passed_tasks: "1",
    total_tasks: 1,
    reward: 1,
  })),
  (error) => error instanceof ResultParseError && error.code === "invalid_shape",
);

for (const [input, code] of [
  [null, "malformed_json"],
  [JSON.stringify({}), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v2", status: "success", run_id: "run" }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "pending", run_id: "run" }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "", passed_tasks: 1, total_tasks: 1, reward: 1 }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "run", passed_tasks: -1, total_tasks: 1, reward: 1 }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "run", passed_tasks: 2, total_tasks: 1, reward: 1 }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "run", passed_tasks: 0, total_tasks: 0, reward: 1 }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "run", passed_tasks: 1, total_tasks: 1.5, reward: 1 }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "success", run_id: "run", passed_tasks: 1, total_tasks: 1, reward: null }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "error", run_id: "run", error_code: "", message: "failed" }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "error", run_id: "run", error_code: "failed", message: "" }), "invalid_shape"],
  [JSON.stringify({ schema_version: "single_run_result.v1", status: "error", run_id: "run", error_code: "failed", message: "failed", reward: 0 }), "invalid_shape"],
]) {
  assert.throws(
    () => parseSingleRunResult(input),
    (error) => error instanceof ResultParseError && error.code === code,
  );
}

console.log("typed single-run result parser passed");
