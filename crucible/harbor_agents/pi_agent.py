"""Run the preinstalled Pi coding agent in Harbor."""

from __future__ import annotations

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from .adapter_common import AdapterBase


class PiAgent(AdapterBase, BaseInstalledAgent):
    """Harbor adapter for the installed Pi coding-agent CLI."""

    ADAPTER_NAME = "pi"
    PACKAGE_NAME = "@earendil-works/pi-coding-agent"
    BINARY_NAME = "pi"
    DEFAULT_VERSION = "0.83.0"
    _VERSION_COMMAND = 'export PATH="$HOME/.bun/bin:$PATH"; pi --version'
    _VERSION_PATH = 'export PATH="$HOME/.bun/bin:$PATH"; '
    _OUTPUT_FILENAME = "pi.jsonl"
    _ATTESTATION_FILENAME = "pi.attestation.json"
    _TOOL_MANIFEST = "read,edit,write"
    _MODEL_ERROR_LABEL = "Pi"
    _THINKING_LEVELS = {"off", "minimal", "low", "medium", "high", "xhigh", "max"}
    _SETTINGS_ENV = "PI_CODING_AGENT_DIR"
    _PATH_EXPORT = 'export PATH="$HOME/.bun/bin:$PATH"; '
    _USAGE_EVENT_TYPES = {"message_end"}
    _USAGE_NESTED_MESSAGE = True
    _USAGE_ASSISTANT_ONLY = True

    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        await self._run_adapter(instruction, environment)

