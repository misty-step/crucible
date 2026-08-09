"""Run the preinstalled Prime Agent with a confined IPython kernel."""

from __future__ import annotations

from pathlib import Path

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext

from .adapter_common import (
    PRIME_KERNEL_WRAPPER,
    AdapterBase,
    transcript_messages,
)


class PrimeAgent(AdapterBase, BaseInstalledAgent):
    """Harbor adapter for the installed Prime Agent binary."""

    ADAPTER_NAME = "prime"
    PACKAGE_NAME = "prime-agent"
    BINARY_NAME = "prime-agent"
    DEFAULT_VERSION = "0.7.0"
    _VERSION_COMMAND = "prime-agent --version"
    _OUTPUT_FILENAME = "prime.jsonl"
    _ATTESTATION_FILENAME = "prime.attestation.json"
    _TOOL_MANIFEST = "ipython"
    _THINKING_LEVELS = {"off", "minimal", "low", "medium", "high", "xhigh", "max"}
    _SETTINGS_ENV = "PRIME_AGENT_CODING_AGENT_DIR"
    _TRANSCRIPT_EVENT_TYPES = {"assistant", "message_end"}
    _TRANSCRIPT_NESTED_MESSAGE = False

    async def _install_extra(self, environment) -> None:
        await environment.upload_file(Path(__file__).with_name("prime_kernel_wrapper.sh"), PRIME_KERNEL_WRAPPER)
        await self.exec_as_root(environment, f"chmod 755 {PRIME_KERNEL_WRAPPER}")
        await self.exec_as_agent(
            environment,
            command=(
                "command -v bwrap >/dev/null; "
                "bwrap --die-with-parent --unshare-user --uid 0 --gid 0 --unshare-net --proc /proc --dev /dev "
                "--ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib "
                "--ro-bind /lib64 /lib64 /usr/bin/true"
            ),
        )

    def _extra_environment(self) -> dict[str, str]:
        return {"PRIME_AGENT_KERNEL_PYTHON": PRIME_KERNEL_WRAPPER}

    def _shell_exports(self) -> str:
        return (
            'workspace="$(pwd -P)"; export PRIME_TASK_WORKSPACE="$workspace"; '
            f"export PRIME_AGENT_KERNEL_PYTHON={PRIME_KERNEL_WRAPPER}; "
        )

    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        await self._run_adapter(instruction, environment)

    def _raise_on_model_error(self) -> None:
        for message in transcript_messages(
            self.logs_dir / self._OUTPUT_FILENAME,
            adapter=self.ADAPTER_NAME,
            event_types=self._TRANSCRIPT_EVENT_TYPES,
            nested_message=self._TRANSCRIPT_NESTED_MESSAGE,
        ):
            if message.get("stopReason") == "error":
                detail = str(message.get("errorMessage") or "provider error")[:300]
                raise RuntimeError(f"Prime model call failed: {detail}")
