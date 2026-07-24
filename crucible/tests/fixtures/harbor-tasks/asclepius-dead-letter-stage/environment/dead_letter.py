"""Retry policy for messages rescued from the dead-letter queue."""

ACTIVE_RETRY_STAGES = frozenset({"scheduled", "running"})
RETIRED_STAGES = frozenset({"completed", "cancelled", "failed"})


def should_retry_dead_letter(stage: str) -> bool:
    """Return whether a dead-lettered message may re-enter active work."""
    return stage not in RETIRED_STAGES
