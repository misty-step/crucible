"use strict";

function createQueue(_statePath, dispatch) {
  return {
    accept(event) {
      if (!event || typeof event.id !== "string" || event.id.length === 0) {
        return { accepted: false, duplicate: false, reason: "invalid_event_id" };
      }
      dispatch(event);
      return { accepted: true, duplicate: false };
    },
  };
}

module.exports = { createQueue };
