"""Shared adapter policy, process, and receipt helpers."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import shlex
import tempfile
from typing import Any, Iterable, Iterator

from . import AdapterSetupError
from .process_guard import MINT_GATEWAY_BASE_URL, MINT_OPENROUTER_MARKER



PROCESS_GUARD = "/usr/local/bin/crucible-process-guard"
PRIME_KERNEL_WRAPPER = "/usr/local/bin/crucible-prime-kernel-wrapper"
MAX_TURNS = 12
TIMEOUT_SECONDS = 900
COMPOSITIONS = ("native_default", "controlled_raw", "controlled_enriched")
DEFAULT_COMPOSITION = "controlled_raw"


def validate_composition(value: str | None) -> str:
    composition = (value or DEFAULT_COMPOSITION).strip().lower()
    if composition not in COMPOSITIONS:
        choices = ", ".join(COMPOSITIONS)
        raise ValueError(f"composition must be one of: {choices}")
    return composition


def parse_openrouter_model(model_name: str | None) -> tuple[str, str]:
    if not isinstance(model_name, str) or model_name != model_name.strip():
        raise ValueError("model name must be a string in openrouter/model format")
    if not model_name or "/" not in model_name or any(char.isspace() for char in model_name):
        raise ValueError("model name must be in openrouter/model format")
    provider, model = model_name.split("/", 1)
    if provider != "openrouter" or not model:
        raise ValueError("all Harbor adapters require an openrouter/model name")
    return provider, model


def validate_mint_base_url(value: str) -> str:
    if value != MINT_GATEWAY_BASE_URL:
        raise ValueError(
            "mint_base_url is required and must be "
            f"{MINT_GATEWAY_BASE_URL}"
        )
    return value


def mint_environment(*, mint_base_url: str) -> dict[str, str]:
    return {
        "OPENROUTER_API_KEY": MINT_OPENROUTER_MARKER,
        "OPENROUTER_BASE_URL": validate_mint_base_url(mint_base_url),
    }


def settings_json(adapter: str, *, composition: str | None = None) -> str:
    composition = validate_composition(composition)
    retry: dict[str, object] = {
        "enabled": False,
        "maxRetries": 0,
        "provider": {"maxRetries": 0},
    }
    if adapter == "omp":
        retry.update({"modelFallback": False, "fallbackChains": {}})
    if adapter == "omp" and composition == "native_default":
        return "\n".join(
            (
                "retry:",
                "  enabled: false",
                "  maxRetries: 0",
                "  provider:",
                "    maxRetries: 0",
                "  modelFallback: false",
                "  fallbackChains: {}",
            )
        ) + "\n"
    return json.dumps({"retry": retry}, sort_keys=True, separators=(",", ":"))


def models_json(
    adapter: str,
    model_name: str,
    reasoning_level: str,
    *,
    mint_base_url: str,
) -> str:
    """Render the private, exact-model catalog used by controlled runs."""
    _, model = parse_openrouter_model(model_name)
    if adapter not in {"prime", "pi", "omp"}:
        raise ValueError(f"unknown adapter {adapter!r}")
    credential_reference = "OPENROUTER_API_KEY" if adapter == "prime" else MINT_OPENROUTER_MARKER
    return json.dumps(
        {
            "providers": {
                "openrouter": {
                    "api": "openai-completions",
                    "apiKey": credential_reference,
                    "authHeader": True,
                    "baseUrl": validate_mint_base_url(mint_base_url),
                    "models": [
                        {
                            "id": model,
                            "reasoning": True,
                            "thinkingLevelMap": {reasoning_level: reasoning_level},
                            "compat": {"openRouterRouting": {"allow_fallbacks": False}},
                        }
                    ],
                }
            }
        },
        sort_keys=True,
        separators=(",", ":"),
    ) + "\n"


def config_digest(settings: str, catalog: str = "", *, mint_base_url: str) -> str:
    identity = {"settings": settings, "catalog": catalog, "mint_base_url": validate_mint_base_url(mint_base_url)}
    return sha256_text(json.dumps(identity, sort_keys=True, separators=(",", ":")))


def sha256_text(value: str) -> str:
    return hashlib.sha256(value.encode()).hexdigest()


def controlled_context_flags(adapter: str, composition: str) -> list[str]:
    if composition == "native_default":
        return []
    if adapter in {"prime", "pi"}:
        return [
            "--no-context-files",
            "--no-extensions",
            "--no-prompt-templates",
            "--no-skills",
            "--no-themes",
        ]
    return ["--no-extensions", "--no-rules", "--no-skills"]


def tool_manifest_for(adapter: str, composition: str, version: str, controlled_manifest: str) -> str:
    if validate_composition(composition) == "native_default":
        return f"native-default:{adapter}:{version}"
    return controlled_manifest


def build_argv(
    adapter: str,
    *,
    composition: str,
    provider: str | None,
    model: str | None,
    thinking: str | None,
    instruction: str,
    profile: str | None = None,
) -> list[str]:
    """Keep each installed CLI's argv dialect explicit and versioned."""
    composition = validate_composition(composition)
    if composition == "native_default":
        provider = model = thinking = None
    controlled = composition != "native_default"
    if adapter == "prime":
        argv = ["prime-agent", "--mode", "json"]
        if controlled:
            argv += ["--tools", "ipython"]
        argv += ["--no-session"]
        argv += controlled_context_flags(adapter, composition)
        if thinking:
            argv += ["--thinking", thinking]
        if provider and model:
            argv += ["--model", f"{provider}/{model}"]
        argv += ["-p", instruction]
        return argv
    if adapter == "pi":
        argv = ["pi", "--mode", "json", "--no-session"]
        if controlled:
            argv += ["--tools", "read,edit,write"]
        argv += controlled_context_flags(adapter, composition)
        if thinking:
            argv += ["--thinking", thinking]
        if provider and model:
            argv += ["--provider", provider, "--model", model]
        argv += ["-p", instruction]
        return argv
    if adapter == "omp":
        if not profile:
            raise ValueError("OMP command requires a fresh profile")
        argv = ["omp", "--profile", profile, "--mode", "json", "--no-session"]
        if controlled:
            argv += ["--no-lsp", "--no-pty", "--tools", "read,edit,write"]
        argv += ["--max-time", str(TIMEOUT_SECONDS)]
        argv += controlled_context_flags(adapter, composition)
        if controlled:
            argv += ["--approval-mode", "yolo"]
        if thinking:
            argv += ["--thinking", thinking]
        if provider and model:
            argv += ["--provider", provider, "--model", model]
        argv += ["-p", instruction]
        return argv
    raise ValueError(f"unknown adapter {adapter!r}")


def guard_argv(
    *,
    adapter: str,
    transcript: str,
    attestation: str,
    composition: str,
    provider_route: str | None,
    effort: str | None,
    version: str,
    expected_identity: str | None,
    tool_manifest: str,
    config_digest: str,
    command: Iterable[str],
) -> list[str]:
    args = [
        PROCESS_GUARD,
        "--adapter",
        adapter,
        "--transcript",
        transcript,
        "--attestation",
        attestation,
        "--composition",
        composition,
        "--expected-base-url",
        MINT_GATEWAY_BASE_URL,
    ]
    if provider_route:
        args += ["--provider-route", provider_route]
    if effort:
        args += ["--reasoning-level", effort]
    args += [
        "--version",
        version,
        "--turn-limit",
        str(MAX_TURNS),
        "--timeout-seconds",
        str(TIMEOUT_SECONDS),
        "--tool-manifest-digest",
        sha256_text(tool_manifest),
        "--config-digest",
        config_digest,
    ]
    if expected_identity:
        args += ["--expected-identity", expected_identity]
    return args + ["--"] + list(command)


def shell_exec(argv: Iterable[str]) -> str:
    return " ".join(shlex.quote(value) for value in argv)


def jsonl_events(path: Path) -> Iterator[dict[str, Any]]:
    for line in path.read_text().splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict):
            yield event


def transcript_messages(
    path: Path,
    *,
    adapter: str,
    event_types: set[str],
    nested_message: bool,
) -> list[dict[str, Any]]:
    if not path.exists():
        raise RuntimeError(f"{adapter} exited without writing its JSONL transcript")
    messages = []
    for event in jsonl_events(path):
        if event.get("type") not in event_types:
            continue
        message = (event.get("message") or {}) if nested_message else (event.get("message") or event)
        if message.get("role") not in ({"assistant"} if nested_message else {None, "assistant"}):
            continue
        messages.append(message)
    if not messages:
        raise RuntimeError(f"{adapter} transcript contains no completed assistant message")
    return messages


def usage_totals(
    path: Path,
    *,
    event_types: set[str] | None,
    nested_message: bool,
    assistant_only: bool,
) -> tuple[int, int, int, float]:
    input_tokens = output_tokens = cached = 0
    cost_usd = 0.0
    for event in jsonl_events(path):
        if event_types is not None and event.get("type") not in event_types:
            continue
        value = (event.get("message") or {}) if nested_message else event
        if assistant_only and value.get("role") != "assistant":
            continue
        usage = value.get("usage") or {}
        input_tokens += usage.get("input", 0)
        output_tokens += usage.get("output", 0)
        cached += usage.get("cacheRead", 0)
        cost_usd += (usage.get("cost") or {}).get("total", 0.0)
    return input_tokens, output_tokens, cached, cost_usd


class AdapterBase:
    """Common Harbor lifecycle; subclasses retain argv and JSONL dialect seams."""

    ADAPTER_NAME: str
    PACKAGE_NAME: str
    BINARY_NAME: str
    DEFAULT_VERSION: str
    _VERSION_COMMAND: str
    _VERSION_PATH = ""
    _THINKING_LEVELS: set[str]
    _TOOL_MANIFEST: str
    _MODEL_ERROR_LABEL: str
    _MODEL_ERROR_STATUS = False
    _SETTINGS_ENV: str | None = None
    _SETTINGS_FILENAME = "settings.json"
    _PROFILE_SETTINGS = False
    _PATH_EXPORT = ""
    _USAGE_EVENT_TYPES: set[str] | None = None
    _USAGE_NESTED_MESSAGE = False
    _USAGE_ASSISTANT_ONLY = False
    _TRANSCRIPT_EVENT_TYPES: set[str] = {"message_end"}
    _TRANSCRIPT_NESTED_MESSAGE = True

    def __init__(
        self,
        *args,
        composition: str | None = None,
        thinking: str | None = None,
        mint_base_url: str,
        **kwargs,
    ):
        self._composition = validate_composition(composition)
        self._mint_base_url = validate_mint_base_url(mint_base_url)
        model_override = next(
            (kwargs[name] for name in ("model_name", "model") if name in kwargs and kwargs[name] is not None),
            None,
        )
        if {"default_model", "default_effort"} & kwargs.keys():
            raise ValueError("default_model/default_effort are not supported")
        if self._composition == "native_default":
            if thinking is not None or model_override is not None:
                raise ValueError("native_default accepts no model or thinking override")
            self._thinking = None
        else:
            if thinking is not None and thinking not in self._THINKING_LEVELS:
                raise ValueError(f"thinking must be one of: {', '.join(sorted(self._THINKING_LEVELS))}")
            self._thinking = thinking or "high"
        super().__init__(*args, **kwargs)

    @classmethod
    def name(cls) -> str:
        return cls.ADAPTER_NAME

    def get_version_command(self) -> str:
        return self._VERSION_COMMAND

    def parse_version(self, stdout: str) -> str:
        tokens = stdout.replace("/", " ").split()
        return self.DEFAULT_VERSION if self.DEFAULT_VERSION in tokens else stdout.strip().splitlines()[-1].strip()

    def _version_check_command(self, version: str) -> str:
        expected = shlex.quote(version)
        label = shlex.quote(self.BINARY_NAME + " version mismatch:")
        return (
            f"set -eu; {self._VERSION_PATH}command -v {self.BINARY_NAME} >/dev/null; "
            f'observed="$({self.BINARY_NAME} --version 2>&1)"; '
            f"printf '%s\\n' \"$observed\" | tr '/[:space:]' '\\n' | grep -Fqx -- {expected} || "
            f"{{ printf '%s\\n' {label} \"$observed\" >&2; exit 78; }}"
        )

    async def install(self, environment) -> None:
        version = self._version or self.DEFAULT_VERSION
        try:
            await self.exec_as_agent(environment, command=self._version_check_command(version))
        except Exception as error:
            raise AdapterSetupError(
                f"{self.ADAPTER_NAME}_binary_unavailable",
                f"preinstall {self.PACKAGE_NAME}@{version} and select {self.BINARY_NAME}: {error}",
            ) from error
        await environment.upload_file(Path(__file__).with_name("process_guard.py"), PROCESS_GUARD)
        await self.exec_as_root(environment, f"chmod 755 {PROCESS_GUARD}")
        await self._install_extra(environment)

    async def _install_extra(self, environment) -> None:
        return None

    def _extra_environment(self) -> dict[str, str]:
        return {}

    def _shell_exports(self) -> str:
        return ""

    def _settings_dir(self, profile: str | None) -> str:
        if self._PROFILE_SETTINGS:
            if not profile:
                raise ValueError("OMP command requires a fresh profile")
            return f'"$HOME/.omp/profiles/{shlex.quote(profile)}/agent"'
        return f'"${{TMPDIR:-/tmp}}/crucible-{self.ADAPTER_NAME}-${{PPID}}-$$"'

    def _settings_shell(self, config: str, catalog: str, guard: list[str], profile: str | None) -> str:
        settings_dir = self._settings_dir(profile)
        catalog_write = (
            f"printf %s {shlex.quote(catalog)} > \"$settings_dir/models.json\"; " if catalog else ""
        )
        config_path = f'"$settings_dir/{self._SETTINGS_FILENAME}"'
        env_export = f'export {self._SETTINGS_ENV}="$settings_dir"; ' if self._SETTINGS_ENV else ""
        return (
            "set -eu; "
            f"settings_dir={settings_dir}; mkdir -p \"$settings_dir\"; "
            f"printf %s {shlex.quote(config)} > {config_path}; "
            f"{catalog_write}{self._PATH_EXPORT}{env_export}{self._shell_exports()}"
            f"exec {shell_exec(guard)}"
        )

    async def _run_adapter(self, instruction: str, environment, *, profile: str | None = None) -> None:
        controlled = self._composition != "native_default"
        if controlled:
            provider_route = self.model_name if self.model_name and "/" in self.model_name else None
            provider, model = parse_openrouter_model(self.model_name)
            catalog = models_json(
                self.ADAPTER_NAME,
                self.model_name,
                self._thinking,
                mint_base_url=self._mint_base_url,
            )
        else:
            provider_route = provider = model = None
            catalog = ""
        config = settings_json(self.ADAPTER_NAME, composition=self._composition)
        digest = config_digest(config, catalog, mint_base_url=self._mint_base_url)
        if self.ADAPTER_NAME == "omp":
            container_prompt_path = "/tmp/crucible-omp-prompt.txt"
            with tempfile.NamedTemporaryFile(prefix="crucible-omp-prompt-", suffix=".txt") as prompt_file:
                prompt_file.write(instruction.encode("utf-8"))
                prompt_file.flush()
                await environment.upload_file(Path(prompt_file.name), container_prompt_path)
            if environment.default_user is not None:
                await self.exec_as_root(
                    environment,
                    command=(
                        f"chown {shlex.quote(str(environment.default_user))} "
                        f"{shlex.quote(container_prompt_path)}"
                    ),
                )
            instruction = f"@{container_prompt_path}"
        command = build_argv(
            self.ADAPTER_NAME,
            composition=self._composition,
            provider=provider,
            model=model,
            thinking=self._thinking,
            instruction=instruction,
            profile=profile,
        )
        version = self._version or self.DEFAULT_VERSION
        guard = guard_argv(
            adapter=self.ADAPTER_NAME,
            transcript=f"/logs/agent/{self._OUTPUT_FILENAME}",
            attestation=f"/logs/agent/{self._ATTESTATION_FILENAME}",
            composition=self._composition,
            provider_route=provider_route,
            effort=self._thinking if controlled else None,
            version=version,
            expected_identity=provider_route if controlled else None,
            tool_manifest=tool_manifest_for(self.ADAPTER_NAME, self._composition, version, self._TOOL_MANIFEST),
            config_digest=digest,
            command=command,
        )
        await self.exec_as_agent(
            environment,
            command=self._settings_shell(config, catalog, guard, profile),
            env={**mint_environment(mint_base_url=self._mint_base_url), **self._extra_environment()},
        )
        self._raise_on_model_error()

    def _raise_on_model_error(self) -> None:
        for message in transcript_messages(
            self.logs_dir / self._OUTPUT_FILENAME,
            adapter=self.ADAPTER_NAME,
            event_types=self._TRANSCRIPT_EVENT_TYPES,
            nested_message=self._TRANSCRIPT_NESTED_MESSAGE,
        ):
            if message.get("stopReason") == "error":
                detail = str(message.get("errorMessage") or "provider error")[:300]
                suffix = f" (status={message.get('errorStatus')})" if self._MODEL_ERROR_STATUS else ""
                raise RuntimeError(f"{self._MODEL_ERROR_LABEL} model call failed{suffix}: {detail}")

    def populate_context_post_run(self, context) -> None:
        output_file = self.logs_dir / self._OUTPUT_FILENAME
        if not output_file.exists():
            return
        input_tokens, output_tokens, cached, cost_usd = usage_totals(
            output_file,
            event_types=self._USAGE_EVENT_TYPES,
            nested_message=self._USAGE_NESTED_MESSAGE,
            assistant_only=self._USAGE_ASSISTANT_ONLY,
        )
        context.n_input_tokens = input_tokens + cached
        context.n_output_tokens = output_tokens
        context.n_cache_tokens = cached
        context.cost_usd = cost_usd if cost_usd > 0 else None
