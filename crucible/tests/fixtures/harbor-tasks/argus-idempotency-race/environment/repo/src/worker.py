from typing import Callable


def process_next(store, handle: Callable):
    """Process one queued item."""
    item = store.peek()
    if item is None:
        return False
    handle(item)
    store.delete(item.id)
    return True
