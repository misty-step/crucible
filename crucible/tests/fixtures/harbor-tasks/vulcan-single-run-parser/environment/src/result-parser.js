"use strict";

function parseSingleRunResult(rawJson) {
  const value = JSON.parse(rawJson);
  if (value.status === "success") {
    return {
      kind: "success",
      runId: value.run_id,
      passedTasks: value.passed_tasks,
      totalTasks: value.total_tasks,
      reward: value.reward,
    };
  }
  if (value.status === "error") {
    return {
      kind: "error",
      runId: value.run_id,
      errorCode: value.error_code,
      message: value.message,
    };
  }
  throw new Error("unknown result status");
}

module.exports = { parseSingleRunResult };
