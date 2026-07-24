#!/bin/bash
set -euo pipefail

cat > /app/src/result-parser.js <<'EOF'
"use strict";

class ResultParseError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "ResultParseError";
    this.code = code;
  }
}

function fail(code, message) {
  throw new ResultParseError(code, message);
}

function isRecord(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function hasOwn(value, key) {
  return Object.prototype.hasOwnProperty.call(value, key);
}

function parseSingleRunResult(rawJson) {
  if (typeof rawJson !== "string") {
    fail("malformed_json", "single-run result must be a JSON string");
  }

  let value;
  try {
    value = JSON.parse(rawJson);
  } catch (error) {
    fail("malformed_json", "single-run result is not valid JSON");
  }

  if (!isRecord(value) || value.schema_version !== "single_run_result.v1") {
    fail("invalid_shape", "single-run result has an invalid schema");
  }
  if (typeof value.run_id !== "string" || value.run_id.length === 0) {
    fail("invalid_shape", "run_id must be a non-empty string");
  }

  if (value.status === "success") {
    if (
      !Number.isInteger(value.passed_tasks) ||
      !Number.isInteger(value.total_tasks) ||
      !Number.isFinite(value.reward)
    ) {
      fail("invalid_shape", "success counts and reward must be typed values");
    }
    if (value.total_tasks < 1 || value.passed_tasks < 0 || value.passed_tasks > value.total_tasks) {
      fail("invalid_shape", "success counts are outside their bounds");
    }
    if (
      value.passed_tasks !== value.total_tasks ||
      value.reward !== 1 ||
      hasOwn(value, "error_code") ||
      hasOwn(value, "message")
    ) {
      fail("contradictory_success", "success must represent an all-passed run only");
    }
    return {
      kind: "success",
      runId: value.run_id,
      passedTasks: value.passed_tasks,
      totalTasks: value.total_tasks,
      reward: value.reward,
    };
  }

  if (value.status === "error") {
    if (
      typeof value.error_code !== "string" ||
      value.error_code.length === 0 ||
      typeof value.message !== "string" ||
      value.message.length === 0
    ) {
      fail("invalid_shape", "error results need an error code and message");
    }
    if (hasOwn(value, "passed_tasks") || hasOwn(value, "total_tasks") || hasOwn(value, "reward")) {
      fail("invalid_shape", "error results cannot carry success fields");
    }
    return {
      kind: "error",
      runId: value.run_id,
      errorCode: value.error_code,
      message: value.message,
    };
  }

  fail("invalid_shape", "status must be success or error");
}

module.exports = { parseSingleRunResult, ResultParseError };
EOF
