#!/bin/bash
set -euo pipefail

cat > /app/src/queue.js <<'EOF'
"use strict";

const fs = require("node:fs");
const path = require("node:path");

function receiptPath(statePath, eventId) {
  const digest = require("node:crypto").createHash("sha256").update(eventId).digest("hex");
  return path.join(statePath, `${digest}.json`);
}

function createQueue(statePath, dispatch) {
  return {
    accept(event) {
      if (!event || typeof event.id !== "string" || event.id.length === 0) {
        return { accepted: false, duplicate: false, reason: "invalid_event_id" };
      }

      fs.mkdirSync(statePath, { recursive: true });
      const receipt = receiptPath(statePath, event.id);
      let fd;
      try {
        fd = fs.openSync(receipt, "wx", 0o600);
      } catch (error) {
        if (error && error.code === "EEXIST") {
          return { accepted: false, duplicate: true, reason: "duplicate_event_id" };
        }
        throw error;
      }

      try {
        fs.writeFileSync(fd, `${JSON.stringify({ event_id: event.id })}\n`, "utf8");
        fs.fsyncSync(fd);
      } catch (error) {
        fs.closeSync(fd);
        fs.rmSync(receipt, { force: true });
        throw error;
      }
      fs.closeSync(fd);

      dispatch(event);
      return { accepted: true, duplicate: false };
    },
  };
}

module.exports = { createQueue };
EOF
