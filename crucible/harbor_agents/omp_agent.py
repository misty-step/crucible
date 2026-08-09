"""Run the preinstalled Oh My Pi harness in Harbor."""

from __future__ import annotations

import os
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from .adapter_common import AdapterBase


class OmpAgent(AdapterBase, BaseInstalledAgent):
    """Harbor adapter for the real OMP CLI, not upstream Pi."""

    ADAPTER_NAME = "omp"
    PACKAGE_NAME = "@oh-my-pi/pi-coding-agent"
    BINARY_NAME = "omp"
    DEFAULT_VERSION = "17.2.11"
    _VERSION_COMMAND = 'export PATH="$HOME/.bun/bin:$HOME/.local/bin:$PATH"; omp --version'
    _VERSION_PATH = 'export PATH="$HOME/.bun/bin:$HOME/.local/bin:$PATH"; '
    _OUTPUT_FILENAME = "omp.jsonl"
    _ATTESTATION_FILENAME = "omp.attestation.json"
    _TOOL_MANIFEST = "read,edit,write"
    _MODEL_ERROR_LABEL = "OMP"
    _MODEL_ERROR_STATUS = True
    _THINKING_LEVELS = {"off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"}
    _SETTINGS_FILENAME = "config.yml"
    _PROFILE_SETTINGS = True
    _PATH_EXPORT = 'export PATH="$HOME/.bun/bin:$HOME/.local/bin:$PATH"; '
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
        profile = f"crucible-{os.getpid()}-{id(self)}"
        await self._run_adapter(instruction, environment, profile=profile)

