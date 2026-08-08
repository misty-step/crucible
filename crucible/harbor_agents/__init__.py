"""Crucible-owned Harbor adapters."""

from __future__ import annotations


class AdapterSetupError(RuntimeError):
    """Typed setup refusal when a pinned host binary is not preinstalled."""

    def __init__(self, code: str, detail: str):
        super().__init__(f"{code}: {detail}")
        self.code = code
        self.detail = detail


__all__ = ["AdapterSetupError"]
