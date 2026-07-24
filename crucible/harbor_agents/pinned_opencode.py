"""Harbor adapter for the production-pinned OpenCode CLI."""

from harbor.agents.installed.opencode import OpenCode


class PinnedOpenCode(OpenCode):
    """Use Olympus's verified OpenCode release unless explicitly overridden."""

    DEFAULT_VERSION = "1.17.15"

    def __init__(self, *args, version: str | None = None, **kwargs):
        super().__init__(*args, version=version or self.DEFAULT_VERSION, **kwargs)
