from __future__ import annotations
import asyncio
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import types
import unittest

from .adapter_common import (
    MAX_TURNS,
    MINT_GATEWAY_BASE_URL,
    MINT_OPENROUTER_MARKER,
    PRIME_KERNEL_WRAPPER,
    TIMEOUT_SECONDS,
    build_argv,
    config_digest,
    guard_argv,
    mint_environment,
    models_json,
    sha256_text,
    settings_json,
    shell_exec,
    tool_manifest_for,
    validate_mint_base_url,
)



ROOT = Path(__file__).resolve().parent
GUARD = ROOT / "process_guard.py"
HELP_CAPTURE = ROOT / "fixtures" / "host_help.json"

def run_guard(
    tmp: Path,
    *,
    timeout: float,
    producer: str,
    expected: str | None = None,
    requested_effort: str | None = None,
    composition: str = "controlled_raw",
    adapter: str = "fake",
    version: str = "fake",
    provider_endpoint: str | None = MINT_GATEWAY_BASE_URL,
    credential_marker: str | None = MINT_OPENROUTER_MARKER,
):
    if composition != "native_default":
        expected = "openrouter/openai/ok" if expected is None else expected
        requested_effort = "high" if requested_effort is None else requested_effort
    transcript = tmp / "transcript.jsonl"
    attestation = tmp / "attestation.json"
    controlled_manifest = {
        "prime": "ipython",
        "pi": "read,edit,write",
        "omp": "read,edit,write",
    }.get(adapter, "read,edit,write")
    manifest = tool_manifest_for(adapter, composition, version, controlled_manifest)
    argv = [
        sys.executable,
        str(GUARD),
        "--adapter",
        adapter,
        "--transcript",
        str(transcript),
        "--attestation",
        str(attestation),
        "--composition",
        composition,
        "--expected-base-url",
        MINT_GATEWAY_BASE_URL,
    ]
    if expected:
        argv += ["--provider-route", expected]
    if requested_effort:
        argv += ["--reasoning-level", requested_effort]
    argv += [
        "--version",
        version,
        "--turn-limit",
        str(MAX_TURNS),
        "--timeout-seconds",
        str(timeout),
        "--tool-manifest-digest",
        sha256_text(manifest),
        "--config-digest",
        sha256_text(settings_json("omp")),
    ]
    if expected:
        argv += ["--expected-identity", expected]
    argv += [
        "--",
        sys.executable,
        "-c",
        producer,
    ]
    environment = os.environ.copy()
    if provider_endpoint is None:
        environment.pop("OPENROUTER_BASE_URL", None)
    else:
        environment["OPENROUTER_BASE_URL"] = provider_endpoint
    if credential_marker is None:
        environment.pop("OPENROUTER_API_KEY", None)
    else:
        environment["OPENROUTER_API_KEY"] = credential_marker
    result = subprocess.run(argv, env=environment, text=True, capture_output=True, check=False)
    record = json.loads(attestation.read_text())
    return result, record, transcript.read_text()


def adapter_classes():
    try:
        from .omp_agent import OmpAgent
        from .pi_agent import PiAgent
        from .prime_agent import PrimeAgent
        return (OmpAgent, PiAgent, PrimeAgent)
    except ModuleNotFoundError as error:
        if error.name != "harbor":
            raise

    class FakeBaseInstalledAgent:
        def __init__(self, logs_dir, model_name=None, version=None, extra_env=None, **kwargs):
            self.logs_dir = Path(logs_dir)
            self.model_name = model_name
            self._version = version
            self._extra_env = extra_env or {}
            self._constructor_kwargs = kwargs

        def _get_env(self, name):
            return self._extra_env.get(name)

    installed_base = types.ModuleType("harbor.agents.installed.base")
    installed_base.BaseInstalledAgent = FakeBaseInstalledAgent
    installed_base.with_prompt_template = lambda function: function
    for name in (
        "harbor",
        "harbor.agents",
        "harbor.agents.installed",
        "harbor.environments",
        "harbor.models",
        "harbor.models.agent",
    ):
        sys.modules.setdefault(name, types.ModuleType(name))
    sys.modules["harbor.agents.installed.base"] = installed_base
    environment_base = types.ModuleType("harbor.environments.base")
    environment_base.BaseEnvironment = object
    sys.modules["harbor.environments.base"] = environment_base
    context_module = types.ModuleType("harbor.models.agent.context")
    context_module.AgentContext = object
    sys.modules["harbor.models.agent.context"] = context_module
    from .omp_agent import OmpAgent
    from .pi_agent import PiAgent
    from .prime_agent import PrimeAgent
    return (OmpAgent, PiAgent, PrimeAgent)


class RecordingEnvironment:
    def __init__(self):
        self.uploads = []
        self.default_user = None

    async def upload_file(self, source, destination):
        source = Path(source)
        self.uploads.append((source, destination, source.read_bytes()))


class AdapterContractTests(unittest.TestCase):
    def test_host_help_accepts_only_captured_supported_shapes(self):
        capture = json.loads(HELP_CAPTURE.read_text())
        for command, contract in capture.items():
            version = subprocess.run([command, "--version"], text=True, capture_output=True, check=False)
            self.assertEqual(version.returncode, 0, version.stderr)
            self.assertIn(contract["version"], version.stdout + version.stderr)
            result = subprocess.run([command, "--help"], text=True, capture_output=True, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            help_text = result.stdout + result.stderr
            for marker in contract["required"]:
                self.assertIn(marker, help_text, f"{command} help lost {marker}")
            for removed in contract["removed"]:
                pattern = rf"(?<![A-Za-z0-9_-]){re.escape(removed)}(?![A-Za-z0-9_-])"
                self.assertIsNone(re.search(pattern, help_text), f"{command} help accepts removed {removed}")

    def test_parse_version_normalizes_declared_version_token(self):
        for adapter_class in adapter_classes():
            with self.subTest(adapter=adapter_class.name()):
                agent = object.__new__(adapter_class)
                self.assertEqual(
                    agent.parse_version(f"{agent.BINARY_NAME}/{agent.DEFAULT_VERSION}\n"),
                    agent.DEFAULT_VERSION,
                )

    def test_version_check_requires_an_exact_output_token(self):
        prime_class = next(agent for agent in adapter_classes() if agent.name() == "prime")
        agent = object.__new__(prime_class)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / agent.BINARY_NAME
            binary.write_text("#!/bin/sh\nprintf '%s\\n' 'prime-agent 11.2.30'\n")
            binary.chmod(0o755)
            environment = {**os.environ, "PATH": f"{root}:/usr/bin:/bin"}
            command = agent._version_check_command("1.2.3")
            mismatch = subprocess.run(
                ["sh", "-c", command],
                env=environment,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(mismatch.returncode, 78)
            binary.write_text("#!/bin/sh\nprintf '%s\\n' 'omp/17.2.11'\n")
            slash = subprocess.run(
                ["sh", "-c", agent._version_check_command("17.2.11")],
                env=environment,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(slash.returncode, 0, slash.stderr)
            binary.write_text("#!/bin/sh\nprintf '%s\\n' 'prime-agent 1.2.3' >&2\n")
            exact = subprocess.run(
                ["sh", "-c", command],
                env=environment,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(exact.returncode, 0, exact.stderr)

    def test_prime_command_shape(self):
        command = build_argv(
            "prime",
            composition="controlled_raw",
            provider="openrouter",
            model="openai/ok",
            thinking="high",
            instruction="task",
        )
        self.assertEqual(
            command,
            [
                "prime-agent",
                "--mode",
                "json",
                "--tools",
                "ipython",
                "--no-session",
                "--no-context-files",
                "--no-extensions",
                "--no-prompt-templates",
                "--no-skills",
                "--no-themes",
                "--thinking",
                "high",
                "--model",
                "openrouter/openai/ok",
                "-p",
                "task",
            ],
        )
        self.assertNotIn("--provider", command)

    def test_pi_command_shape(self):
        command = build_argv(
            "pi",
            composition="controlled_raw",
            provider="openrouter",
            model="openai/ok",
            thinking="high",
            instruction="task",
        )
        self.assertEqual(
            command,
            [
                "pi",
                "--mode",
                "json",
                "--no-session",
                "--tools",
                "read,edit,write",
                "--no-context-files",
                "--no-extensions",
                "--no-prompt-templates",
                "--no-skills",
                "--no-themes",
                "--thinking",
                "high",
                "--provider",
                "openrouter",
                "--model",
                "openai/ok",
                "-p",
                "task",
            ],
        )

    def test_omp_command_shape(self):
        command = build_argv(
            "omp",
            composition="controlled_raw",
            provider="openrouter",
            model="openai/ok",
            thinking="high",
            instruction="task",
            profile="crucible-test",
        )
        self.assertEqual(
            command,
            [
                "omp",
                "--profile",
                "crucible-test",
                "--mode",
                "json",
                "--no-session",
                "--no-lsp",
                "--no-pty",
                "--tools",
                "read,edit,write",
                "--max-time",
                "900",
                "--no-extensions",
                "--no-rules",
                "--no-skills",
                "--approval-mode",
                "yolo",
                "--thinking",
                "high",
                "--provider",
                "openrouter",
                "--model",
                "openai/ok",
                "-p",
                "task",
            ],
        )

    def test_native_argv_has_no_manifest_overrides(self):
        expected = {
            "prime": ["prime-agent", "--mode", "json", "--no-session", "-p", "task"],
            "pi": ["pi", "--mode", "json", "--no-session", "-p", "task"],
            "omp": [
                "omp",
                "--profile",
                "crucible-test",
                "--mode",
                "json",
                "--no-session",
                "--max-time",
                "900",
                "-p",
                "task",
            ],
        }
        for adapter, expected_argv in expected.items():
            kwargs = {"profile": "crucible-test"} if adapter == "omp" else {}
            native = build_argv(
                adapter,
                composition="native_default",
                provider="openrouter",
                model="openai/ok",
                thinking="high",
                instruction="task",
                **kwargs,
            )
            self.assertEqual(native, expected_argv)

    def test_native_settings_are_retry_only(self):
        for adapter in ("prime", "pi", "omp"):
            settings = settings_json(adapter, composition="native_default")
            self.assertNotIn("defaultProvider", settings)
            self.assertNotIn("defaultModel", settings)
            self.assertNotIn("defaultThinkingLevel", settings)
            self.assertNotIn("modelRoles", settings)
            self.assertIn("retry", settings)
            if adapter != "omp":
                parsed = json.loads(settings)
                self.assertEqual(parsed["retry"]["maxRetries"], 0)

    def test_controlled_settings_remain_retry_free(self):
        for adapter in ("prime", "pi", "omp"):
            settings = settings_json(adapter, composition="controlled_raw")
            if adapter == "omp":
                settings = json.loads(settings)
            else:
                settings = json.loads(settings)
            self.assertFalse(settings["retry"]["enabled"])
            self.assertEqual(settings["retry"]["maxRetries"], 0)

    def test_base_url_policy(self):
        with self.assertRaises(ValueError):
            validate_mint_base_url(None)
        self.assertEqual(validate_mint_base_url(MINT_GATEWAY_BASE_URL), MINT_GATEWAY_BASE_URL)
        for value in (
            "",
            MINT_GATEWAY_BASE_URL.replace("mint-gateway", "localhost"),
            MINT_GATEWAY_BASE_URL.replace("openrouter.ai", "example.com"),
            "http://mint.tail5f5eb4.ts.net:4949/proxy/https/openrouter.ai/api/v1",
            MINT_GATEWAY_BASE_URL + "/",
        ):
            with self.subTest(value=value), self.assertRaises(ValueError):
                validate_mint_base_url(value)

    def test_mint_environment_requires_gateway(self):
        with self.assertRaises(ValueError):
            mint_environment(mint_base_url=None)
        self.assertEqual(
            mint_environment(mint_base_url=MINT_GATEWAY_BASE_URL)["OPENROUTER_BASE_URL"],
            MINT_GATEWAY_BASE_URL,
        )

    def test_config_digest_binds_required_gateway_url(self):
        settings = settings_json("omp", composition="native_default")
        with self.assertRaises(TypeError):
            config_digest(settings)
        self.assertEqual(
            config_digest(settings, mint_base_url=MINT_GATEWAY_BASE_URL),
            config_digest(settings, "", mint_base_url=MINT_GATEWAY_BASE_URL),
        )
    def test_controlled_catalog_is_gateway_routed_and_exact(self):
        model_name = "openrouter/deepseek/deepseek-v4-flash"
        for adapter in ("prime", "pi", "omp"):
            with self.subTest(adapter=adapter):
                catalog = json.loads(
                    models_json(
                        adapter,
                        model_name,
                        "high",
                        mint_base_url=MINT_GATEWAY_BASE_URL,
                    )
                )
                provider = catalog["providers"]["openrouter"]
                self.assertEqual(provider["baseUrl"], MINT_GATEWAY_BASE_URL)
                self.assertEqual(provider["api"], "openai-completions")
                self.assertEqual(
                    provider["apiKey"],
                    "OPENROUTER_API_KEY" if adapter == "prime" else MINT_OPENROUTER_MARKER,
                )
                self.assertNotIn("sk-", json.dumps(catalog))
                model = provider["models"]
                self.assertEqual([entry["id"] for entry in model], ["deepseek/deepseek-v4-flash"])
                self.assertTrue(model[0]["reasoning"])
                self.assertEqual(model[0]["thinkingLevelMap"], {"high": "high"})
                self.assertFalse(model[0]["compat"]["openRouterRouting"]["allow_fallbacks"])

                settings = settings_json(adapter, composition="controlled_raw")
                self.assertNotEqual(
                    config_digest(settings, mint_base_url=MINT_GATEWAY_BASE_URL),
                    config_digest(settings, json.dumps(catalog), mint_base_url=MINT_GATEWAY_BASE_URL),
                )



    def test_controlled_adapters_write_catalog_beside_settings(self):
        model_name = "openrouter/deepseek/deepseek-v4-flash"
        adapters = zip(adapter_classes(), ("omp.jsonl", "pi.jsonl", "prime.jsonl"))
        for adapter_class, output_name in adapters:
            with self.subTest(adapter=adapter_class.name()), tempfile.TemporaryDirectory() as directory:
                logs_dir = Path(directory)
                agent = adapter_class(
                    logs_dir=logs_dir,
                    model_name=model_name,
                    composition="controlled_raw",
                    thinking="high",
                    mint_base_url=MINT_GATEWAY_BASE_URL,
                )
                captured = {}

                async def fake_exec(environment, *, command, env=None):
                    captured["command"] = command
                    captured["env"] = env
                    (logs_dir / output_name).write_text(
                        '{"type":"message_end","message":{"role":"assistant"}}\n'
                    )

                agent.exec_as_agent = fake_exec
                asyncio.run(agent.run("task", RecordingEnvironment(), object()))
                if adapter_class.name() == "omp":
                    self.assertIn("config.yml", captured["command"])
                    self.assertNotIn("settings.json", captured["command"])
                else:
                    self.assertIn("settings.json", captured["command"])
                self.assertIn("models.json", captured["command"])
                self.assertIn(MINT_GATEWAY_BASE_URL, captured["command"])
                self.assertEqual(captured["env"]["OPENROUTER_BASE_URL"], MINT_GATEWAY_BASE_URL)
                self.assertIn("deepseek/deepseek-v4-flash", captured["command"])
                self.assertNotIn("sk-", captured["command"])

    def test_omp_large_prompt_uploads_exact_bytes_and_cleans_host_file(self):
        OmpAgent = next(agent for agent in adapter_classes() if agent.name() == "omp")
        with tempfile.TemporaryDirectory() as directory:
            logs_dir = Path(directory)
            agent = OmpAgent(
                logs_dir=logs_dir,
                model_name="openrouter/deepseek/deepseek-v4-flash",
                composition="controlled_raw",
                thinking="high",
                mint_base_url=MINT_GATEWAY_BASE_URL,
            )
            environment = RecordingEnvironment()
            environment.default_user = "10001:10001"
            captured = {}

            async def fake_exec(environment, *, command, env=None):
                captured["command"] = command
                (logs_dir / "omp.jsonl").write_text(
                    '{"type":"message_end","message":{"role":"assistant"}}\n'
                )

            async def fake_root_exec(environment, *, command, env=None):
                captured["root_command"] = command

            instruction = "π\n" + ("x" * (256 * 1024))
            instruction_bytes = instruction.encode("utf-8")
            self.assertGreater(len(instruction_bytes), 256 * 1024)
            agent.exec_as_root = fake_root_exec
            agent.exec_as_agent = fake_exec
            asyncio.run(agent.run(instruction, environment, object()))

            self.assertEqual(len(environment.uploads), 1)
            source, destination, uploaded = environment.uploads[0]
            self.assertEqual(uploaded, instruction_bytes)
            self.assertFalse(source.exists())
            self.assertEqual(destination, "/tmp/crucible-omp-prompt.txt")
            self.assertEqual(
                captured["root_command"],
                "chown 10001:10001 /tmp/crucible-omp-prompt.txt",
            )
            self.assertIn(f"-p @{destination}", captured["command"])
            self.assertLess(len(captured["command"]), 4096)

    def test_adapters_fail_when_transcript_reports_provider_error(self):
        adapters = zip(adapter_classes(), ("omp.jsonl", "pi.jsonl", "prime.jsonl"), ("OMP", "Pi", "Prime"))
        for adapter_class, output_name, label in adapters:
            with self.subTest(adapter=adapter_class.name()), tempfile.TemporaryDirectory() as directory:
                logs_dir = Path(directory)
                agent = adapter_class(
                    logs_dir=logs_dir,
                    model_name="openrouter/deepseek/deepseek-v4-flash",
                    composition="controlled_raw",
                    thinking="high",
                    mint_base_url=MINT_GATEWAY_BASE_URL,
                )

                async def fake_exec(environment, *, command, env=None):
                    (logs_dir / output_name).write_text(
                        '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"boom","errorStatus":429}}\n'
                    )

                agent.exec_as_agent = fake_exec
                with self.assertRaisesRegex(RuntimeError, f"{label} model call failed"):
                    asyncio.run(agent.run("task", RecordingEnvironment(), object()))


    def test_native_adapters_require_gateway_and_no_harbor_selectors(self):
        for adapter_class in adapter_classes():
            with self.subTest(adapter=adapter_class.name()):
                common = {
                    "logs_dir": Path(tempfile.gettempdir()),
                    "model_name": None,
                    "mint_base_url": MINT_GATEWAY_BASE_URL,
                }
                agent = adapter_class(**common, composition="native_default")
                self.assertNotIn("mint_base_url", getattr(agent, "_constructor_kwargs", {}))
                with self.assertRaises(TypeError):
                    adapter_class(logs_dir=common["logs_dir"], composition="native_default")
                for kwargs in (
                    {"model_name": "openrouter/openai/override"},
                    {"thinking": "high"},
                    {"default_model": "openrouter/openai/ok"},
                    {"default_effort": "high"},
                    {"mint_base_url": "http://localhost:4949/proxy/https/openrouter.ai/api/v1"},
                ):
                    call_kwargs = {
                        "logs_dir": Path(tempfile.gettempdir()),
                        "composition": "native_default",
                        "mint_base_url": MINT_GATEWAY_BASE_URL,
                    }
                    call_kwargs.update(kwargs)
                    with self.assertRaises(ValueError):
                        adapter_class(**call_kwargs)

    def test_native_adapters_do_not_emit_guard_expectations(self):
        adapters = zip(
            adapter_classes(),
            ("omp.jsonl", "pi.jsonl", "prime.jsonl"),
        )
        forbidden = (
            "--provider-route",
            "--reasoning-level",
            "--expected-identity",
            "--provider ",
            "--model ",
            "--thinking ",
            "--tools ",
            "--no-lsp",
            "--no-pty",
            "--no-context-files",
            "--no-extensions",
            "--no-prompt-templates",
            "--no-skills",
            "--no-themes",
            "--no-rules",
            "--approval-mode",
            "models.json",
        )
        for adapter_class, output_name in adapters:
            with self.subTest(adapter=adapter_class.name()):
                with tempfile.TemporaryDirectory() as directory:
                    logs_dir = Path(directory)
                    agent = adapter_class(
                        logs_dir=logs_dir,
                        composition="native_default",
                        mint_base_url=MINT_GATEWAY_BASE_URL,
                    )
                    captured = {}

                    async def fake_exec(environment, *, command, env=None):
                        captured["command"] = command
                        captured["env"] = env
                        (logs_dir / output_name).write_text(
                            '{"type":"message_end","message":{"role":"assistant"}}\n'
                        )

                    agent.exec_as_agent = fake_exec
                    asyncio.run(agent.run("task", RecordingEnvironment(), object()))
                    self.assertFalse(any(marker in captured["command"] for marker in forbidden), captured["command"])
                    self.assertIn(f"--expected-base-url {MINT_GATEWAY_BASE_URL}", captured["command"])
                    expected_env = mint_environment(mint_base_url=MINT_GATEWAY_BASE_URL)
                    if adapter_class.name() == "prime":
                        expected_env["PRIME_AGENT_KERNEL_PYTHON"] = "/usr/local/bin/crucible-prime-kernel-wrapper"
                    self.assertEqual(captured["env"], expected_env)

    def test_manifest_attestation_distinguishes_native_and_controlled(self):
        versions = {"prime": "0.7.0", "pi": "0.83.0", "omp": "17.2.11"}
        controlled_manifests = {
            "prime": "ipython",
            "pi": "read,edit,write",
            "omp": "read,edit,write",
        }
        stream = (ROOT / "fixtures" / "streams" / "native-effort.jsonl").read_text()
        producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
        for adapter, version in versions.items():
            with self.subTest(adapter=adapter), tempfile.TemporaryDirectory() as directory:
                native_result, native, _ = run_guard(
                    Path(directory),
                    timeout=5,
                    producer=producer,
                    composition="native_default",
                    adapter=adapter,
                    version=version,
                )
                self.assertEqual(native_result.returncode, 0)
                native_manifest = f"native-default:{adapter}:{version}"
                self.assertEqual(native["tool_manifest_digest"], sha256_text(native_manifest))
                self.assertEqual(native["tool_manifest_source"], "versioned_native_default")

                controlled_result, controlled, _ = run_guard(
                    Path(directory),
                    timeout=5,
                    producer=producer,
                    adapter=adapter,
                    version=version,
                )
                self.assertEqual(controlled_result.returncode, 0)
                self.assertEqual(
                    controlled["tool_manifest_digest"], sha256_text(controlled_manifests[adapter])
                )
                self.assertEqual(controlled["tool_manifest_source"], "requested_allowlist")
                self.assertNotEqual(native["tool_manifest_digest"], controlled["tool_manifest_digest"])

    def test_adapters_reject_removed_native_defaults(self):
        for adapter_class in adapter_classes():
            with self.subTest(adapter=adapter_class.name()):
                with self.assertRaises(ValueError):
                    adapter_class(
                        logs_dir=Path(tempfile.gettempdir()),
                        composition="controlled_raw",
                        mint_base_url=MINT_GATEWAY_BASE_URL,
                        default_model="openrouter/openai/ok",
                    )


    def test_wrapper_argv(self):
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run(
                [
                    str(ROOT / "prime_kernel_wrapper.sh"),
                    "-c",
                    "import sys; print(repr(sys.argv[1:]))",
                    "--",
                    "first",
                    "two words",
                ],
                env={"PATH": "/usr/bin:/bin", "PRIME_TASK_WORKSPACE": directory},
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "['--', 'first', 'two words']")

    def test_wrapper_ignores_ambient_workspace_override(self):
        with tempfile.TemporaryDirectory() as workspace, tempfile.TemporaryDirectory() as ambient:
            result = subprocess.run(
                [
                    str(ROOT / "prime_kernel_wrapper.sh"),
                    "-c",
                    "import os; print(os.getcwd()); print(os.getenv('PRIME_TASK_WORKSPACE')); print(os.getenv('PRIME_AGENT_KERNEL_PYTHON'))",
                ],
                cwd=workspace,
                env={
                    "PATH": "/usr/bin:/bin",
                    "PRIME_TASK_WORKSPACE": ambient,
                    "PRIME_AGENT_KERNEL_PYTHON": str(Path(ambient) / "python"),
                },
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ["/workspace", "None", "None"])

    def test_prime_run_ignores_ambient_wrapper_and_workspace(self):
        PrimeAgent = adapter_classes()[2]
        with tempfile.TemporaryDirectory() as directory:
            logs_dir = Path(directory)
            agent = PrimeAgent(
                logs_dir=logs_dir,
                composition="controlled_raw",
                model_name="openrouter/openai/ok",
                thinking="high",
                mint_base_url=MINT_GATEWAY_BASE_URL,
                extra_env={
                    "PRIME_AGENT_KERNEL_PYTHON": "/tmp/ambient-python",
                    "PRIME_TASK_WORKSPACE": "/tmp/ambient-workspace",
                },
            )
            captured = {}

            async def fake_exec(environment, *, command, env=None):
                captured["command"] = command
                captured["env"] = env
                (logs_dir / "prime.jsonl").write_text(
                    '{"type":"message_end","message":{"role":"assistant"}}\n'
                )

            agent.exec_as_agent = fake_exec
            asyncio.run(agent.run("task", object(), object()))
            self.assertEqual(captured["env"]["PRIME_AGENT_KERNEL_PYTHON"], PRIME_KERNEL_WRAPPER)
            self.assertIn('workspace="$(pwd -P)"; export PRIME_TASK_WORKSPACE="$workspace"', captured["command"])
            self.assertIn(f"export PRIME_AGENT_KERNEL_PYTHON={PRIME_KERNEL_WRAPPER}", captured["command"])
            self.assertNotIn("/tmp/ambient-python", captured["command"])
            self.assertNotIn("/tmp/ambient-workspace", captured["command"])

    def test_turn_thirteen_is_killed_and_streamed(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            stream = (ROOT / "fixtures" / "streams" / "turn-13.jsonl").read_text()
            producer = f"import sys, time; sys.stdout.write({stream!r}); sys.stdout.flush(); time.sleep(2)"
            result, record, transcript = run_guard(tmp, timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["reason"], "turn_limit_exceeded")
            self.assertEqual(record["turn_count"], 13)
            self.assertEqual(len(transcript.splitlines()), 13)

    def test_timeout_kills_process_group(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            marker = tmp / "child-survived"
            child_code = f"import time; time.sleep(2); open({str(marker)!r}, 'w').write('survived')"
            stream = (ROOT / "fixtures" / "streams" / "timeout.jsonl").read_text()
            producer = (
                "import subprocess, sys, time; "
                f"subprocess.Popen([sys.executable, '-c', {child_code!r}]); "
                f"sys.stdout.write({stream!r}); sys.stdout.flush(); time.sleep(2)"
            )
            result, record, transcript = run_guard(tmp, timeout=0.1, producer=producer)
            self.assertEqual(result.returncode, 124)
            self.assertEqual(record["reason"], "timeout")
            self.assertEqual(record["turn_count"], 0)
            self.assertEqual(transcript.strip(), "started")
            time.sleep(0.2)
            self.assertFalse(marker.exists(), "timeout guard must kill the process group")


    def test_fallback_identity_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            stream = (ROOT / "fixtures" / "streams" / "identity.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["reason"], "identity_mismatch")
            self.assertEqual(record["fallback_count"], 1)
            self.assertEqual(record["expected_identity"], "openrouter/openai/ok")
            self.assertEqual(record["observed_identities"], ["openrouter/openai/fallback"])

    def test_explicit_fallback_marker_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            stream = (ROOT / "fixtures" / "streams" / "fallback.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertEqual(record["reason"], "fallback_detected")
            self.assertEqual(record["fallback_count"], 1)
            self.assertEqual(record["expected_identity"], "openrouter/openai/ok")
            self.assertEqual(record["observed_identities"], ["openrouter/openai/ok"])

    def test_provider_error_fails_attestation(self):
        with tempfile.TemporaryDirectory() as directory:
            stream = (ROOT / "fixtures" / "streams" / "provider-error.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, transcript = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["status"], "failed")
            self.assertEqual(record["reason"], "provider_error")
            self.assertEqual(record["failure_code"], "provider_error")
            self.assertNotEqual(record["exit_code"], 0)
            self.assertIn('"stopReason":"error"', transcript)

    def test_provider_policy_refusal_fails_attestation(self):
        with tempfile.TemporaryDirectory() as directory:
            stream = (ROOT / "fixtures" / "streams" / "provider-policy-refused.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["status"], "failed")
            self.assertEqual(record["reason"], "provider_policy_refused")
            self.assertEqual(record["failure_code"], "provider_policy_refused")
            self.assertNotEqual(record["exit_code"], 0)

    def test_policy_phrase_from_other_provider_is_generic_error(self):
        producer = (
            "import json, sys; "
            "event = {'type':'message_end','message':{"
            "'role':'assistant','provider':'other','stopReason':'error',"
            "'errorMessage':'No endpoints available matching your guardrail restrictions and data policy'}}; "
            "sys.stdout.write(json.dumps(event)+'\\n')"
        )
        with tempfile.TemporaryDirectory() as directory:
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["reason"], "provider_error")
            self.assertEqual(record["failure_code"], "provider_error")

    def test_policy_refusal_accepts_provider_alias_and_wins_precedence(self):
        producer = (
            "import json, sys; "
            "event = {'type':'message_end',"
            "'message':{'role':'assistant','provider':'other','stopReason':'error'},"
            "'data':{'role':'assistant','providerId':'openrouter','stop_reason':'error',"
            "'error_message':'No endpoints available matching your guardrail restrictions and data policy'}}; "
            "sys.stdout.write(json.dumps(event)+'\\n')"
        )
        with tempfile.TemporaryDirectory() as directory:
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["reason"], "provider_policy_refused")
            self.assertEqual(record["failure_code"], "provider_policy_refused")

    def test_policy_phrase_in_non_error_text_is_ignored(self):
        producer = (
            "import json, sys; "
            "event = {'type':'message_end','message':{"
            "'role':'assistant','provider':'openrouter','model':'openai/ok',"
            "'stopReason':'stop','content':'No endpoints available matching your guardrail restrictions and data policy'}}; "
            "sys.stdout.write(json.dumps(event)+'\\n')"
        )
        with tempfile.TemporaryDirectory() as directory:
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertEqual(result.returncode, 0)
            self.assertEqual(record["status"], "passed")
            self.assertIsNone(record["reason"])
            self.assertIsNone(record["failure_code"])

    def test_identity_attestation_requires_and_sorts_observations(self):
        with tempfile.TemporaryDirectory() as directory:
            producer = (
                "import json, sys; "
                "events = ["
                "{'type':'message_end','message':{'role':'assistant','provider':'openrouter','model':'z'}},"
                "{'type':'message_end','message':{'role':'assistant','provider':'openrouter','model':'a'}}"
                "]; sys.stdout.write(''.join(json.dumps(event)+'\\n' for event in events))"
            )
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer, expected="")
            self.assertEqual(result.returncode, 0)
            self.assertEqual(record["status"], "passed")
            self.assertIsNone(record["expected_identity"])
            self.assertEqual(record["observed_identities"], ["openrouter/a", "openrouter/z"])
            self.assertEqual(record["provider_endpoint"], MINT_GATEWAY_BASE_URL)
            self.assertTrue(record["credential_marker_verified"])

        with tempfile.TemporaryDirectory() as directory:
            producer = (
                "import sys; sys.stdout.write("
                "'{\\\"type\\\":\\\"message_end\\\",\\\"message\\\":{\\\"role\\\":\\\"assistant\\\"}}'"
                ")"
            )
            result, record, _ = run_guard(Path(directory), timeout=5, producer=producer)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(record["reason"], "identity_missing")
            self.assertEqual(record["observed_identities"], [])


    def test_guard_rejects_wrong_or_missing_provider_endpoint_before_child(self):
        for endpoint, reason in (
            (None, "provider_endpoint_missing"),
            ("http://mint-gateway:4949/proxy/https/example.com/api/v1", "provider_endpoint_mismatch"),
        ):
            with self.subTest(endpoint=endpoint), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                producer = f"import pathlib; pathlib.Path({str(root / 'child-ran')!r}).touch()"
                result, record, transcript = run_guard(
                    root,
                    timeout=5,
                    producer=producer,
                    composition="native_default",
                    provider_endpoint=endpoint,
                )
                self.assertEqual(result.returncode, 125)
                self.assertEqual(record["reason"], reason)
                self.assertIsNone(record["provider_endpoint"])
                self.assertFalse(record["credential_marker_verified"])
                self.assertFalse((root / "child-ran").exists())
                self.assertEqual(transcript, "")
                serialized = json.dumps(record)
                self.assertNotIn(MINT_OPENROUTER_MARKER, serialized)
                self.assertNotIn("sk-", serialized)

    def test_native_guard_rejects_non_openrouter_provider(self):
        producer = (
            "import json, sys; sys.stdout.write(json.dumps({"
            "'type':'message_end','message':{'role':'assistant',"
            "'provider':'anthropic','model':'claude/ok','stopReason':'stop'}}) + '\\n')"
        )
        with tempfile.TemporaryDirectory() as directory:
            result, record, _ = run_guard(
                Path(directory),
                timeout=5,
                producer=producer,
                composition="native_default",
            )
            self.assertEqual(result.returncode, 125)
            self.assertEqual(record["reason"], "provider_route_mismatch")
            self.assertEqual(record["observed_identities"], ["anthropic/claude/ok"])
            self.assertEqual(record["provider_endpoint"], MINT_GATEWAY_BASE_URL)
            self.assertTrue(record["credential_marker_verified"])
            serialized = json.dumps(record)
            self.assertNotIn(MINT_OPENROUTER_MARKER, serialized)
            self.assertNotIn("sk-", serialized)

    def test_native_guard_accepts_unforced_effort(self):
        with tempfile.TemporaryDirectory() as directory:

            stream = (ROOT / "fixtures" / "streams" / "native-success.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, _ = run_guard(
                Path(directory),
                timeout=5,
                producer=producer,
                composition="native_default",
                adapter="prime",
                version="0.7.0",
            )
            self.assertEqual(result.returncode, 0)
            self.assertEqual(record["status"], "passed")
            self.assertEqual(record["provider_route"], "openrouter/openai/ok")
            self.assertEqual(record["observed_identities"], ["openrouter/openai/ok"])
            self.assertEqual(record["observed_efforts"], [])
            self.assertIsNone(record["effort"])
            self.assertIsNone(record["effort_source"])
            self.assertIsNone(record["expected_identity"])
            self.assertEqual(record["provider_endpoint"], MINT_GATEWAY_BASE_URL)
            self.assertTrue(record["credential_marker_verified"])
            self.assertNotIn(MINT_OPENROUTER_MARKER, json.dumps(record))
            self.assertNotIn("sk-", json.dumps(record))
    def test_guard_rejects_missing_or_wrong_credential_marker(self):
        for marker, reason in (
            (None, "credential_marker_missing"),
            ("not-a-credential", "credential_marker_mismatch"),
        ):
            with self.subTest(marker=marker), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                producer = f"import pathlib; pathlib.Path({str(root / 'child-ran')!r}).touch()"
                result, record, transcript = run_guard(
                    root,
                    timeout=5,
                    producer=producer,
                    composition="native_default",
                    credential_marker=marker,
                )
                self.assertEqual(result.returncode, 125)
                self.assertEqual(record["reason"], reason)
                self.assertEqual(record["provider_endpoint"], MINT_GATEWAY_BASE_URL)
                self.assertFalse(record["credential_marker_verified"])
                self.assertFalse((root / "child-ran").exists())
                self.assertEqual(transcript, "")
                serialized = json.dumps(record)
                self.assertNotIn(MINT_OPENROUTER_MARKER, serialized)
                self.assertNotIn("sk-", serialized)
    def test_guard_redacts_marker_from_transcript_and_attestation(self):
        producer = (
            "import json, sys; event = {'type':'message_end',"
            "'credential':" + repr(MINT_OPENROUTER_MARKER) + ","
            "'message':{'role':'assistant','provider':'openrouter','model':'openai/ok'}}; "
            "sys.stdout.write(json.dumps(event) + '\\n')"
        )
        with tempfile.TemporaryDirectory() as directory:
            result, record, transcript = run_guard(
                Path(directory),
                timeout=5,
                producer=producer,
                composition="native_default",
            )
            self.assertEqual(result.returncode, 0)
            self.assertNotIn(MINT_OPENROUTER_MARKER, transcript)
            self.assertIn("[redacted]", transcript)
            self.assertNotIn(MINT_OPENROUTER_MARKER, json.dumps(record))

    def test_native_guard_rejects_missing_and_mixed_identity(self):
        for fixture, reason in (
            ("native-missing.jsonl", "native_identity_missing"),
            ("native-mixed.jsonl", "native_identity_mixed"),
        ):
            with self.subTest(fixture=fixture), tempfile.TemporaryDirectory() as directory:
                stream = (ROOT / "fixtures" / "streams" / fixture).read_text()
                producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
                result, record, _ = run_guard(
                    Path(directory),
                    timeout=5,
                    producer=producer,
                    composition="native_default",
                    adapter="pi",
                    version="0.83.0",
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(record["reason"], reason)

    def test_native_guard_observes_effort_without_enforcing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            stream = (ROOT / "fixtures" / "streams" / "native-effort.jsonl").read_text()
            producer = f"import sys; sys.stdout.write({stream!r}); sys.stdout.flush()"
            result, record, _ = run_guard(
                Path(directory),
                timeout=5,
                producer=producer,
                composition="native_default",
                adapter="omp",
                version="17.2.11",
            )
            self.assertEqual(result.returncode, 0)
            self.assertEqual(record["observed_efforts"], ["high"])
            self.assertEqual(record["effort"], "high")
            self.assertEqual(record["effort_source"], "observed_jsonl")

        with tempfile.TemporaryDirectory() as directory:
            producer = (
                "import json, sys; events = ["
                "{'type':'thinking_level_change','thinkingLevel':'high'},"
                "{'type':'message_end','message':{'role':'assistant','provider':'openrouter','model':'openai/ok','reasoning_effort':'low'}}"
                "]; sys.stdout.write(''.join(json.dumps(event)+'\\n' for event in events))"
            )
            result, record, _ = run_guard(
                Path(directory),
                timeout=5,
                producer=producer,
                composition="native_default",
                adapter="omp",
                version="17.2.11",
            )
            self.assertEqual(result.returncode, 0)
            self.assertEqual(record["observed_efforts"], ["high", "low"])
    def test_partial_line_timeout_is_not_blocked_by_readline(self):
        with tempfile.TemporaryDirectory() as directory:
            producer = "import sys, time; sys.stdout.write('{partial'); sys.stdout.flush(); time.sleep(2)"
            started = time.monotonic()
            result, record, transcript = run_guard(Path(directory), timeout=0.1, producer=producer)
            elapsed = time.monotonic() - started
            self.assertEqual(result.returncode, 124)
            self.assertEqual(record["reason"], "timeout")
            self.assertLess(elapsed, 1.0)
            self.assertEqual(transcript, "{partial")

    def test_installed_cli_resolves_exact_catalog_model_without_inference(self):
        model_name = "openrouter/deepseek/deepseek-v4-flash"
        specs = (
            ("prime", "prime-agent", ["model", "list", "deepseek/deepseek-v4-flash"]),
            ("pi", "pi", ["--no-session", "--list-models", "deepseek/deepseek-v4-flash"]),
            ("omp", "omp", ["--profile", "catalog-test", "models", "--json"]),
        )
        prime_kernel = Path.home() / ".prime/agent/kernel-venv/bin/python"
        checked = 0
        for adapter, executable, args in specs:
            if shutil.which(executable) is None:
                continue
            if adapter == "prime" and not prime_kernel.exists():
                continue
            with self.subTest(adapter=adapter), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                if adapter == "prime":
                    agent_dir = root / ".prime" / "agent"
                elif adapter == "pi":
                    agent_dir = root / ".pi" / "agent"
                else:
                    agent_dir = root / ".omp" / "profiles" / "catalog-test" / "agent"
                agent_dir.mkdir(parents=True)
                (agent_dir / "models.json").write_text(
                    models_json(adapter, model_name, "high", mint_base_url=MINT_GATEWAY_BASE_URL)
                )
                env = os.environ.copy()
                env.update(
                    {
                        "HOME": str(root),
                        "OPENROUTER_API_KEY": MINT_OPENROUTER_MARKER,
                        "OPENROUTER_BASE_URL": MINT_GATEWAY_BASE_URL,
                        "PI_OFFLINE": "1",
                    }
                )
                if adapter == "prime":
                    env["PRIME_AGENT_CODING_AGENT_DIR"] = str(agent_dir)
                    env["PRIME_AGENT_KERNEL_PYTHON"] = str(prime_kernel)
                try:
                    result = subprocess.run(
                        [executable, *args],
                        env=env,
                        text=True,
                        capture_output=True,
                        timeout=15,
                        check=False,
                    )
                except subprocess.TimeoutExpired as error:
                    self.fail(f"{adapter} catalog resolution timed out: {error}")
                self.assertEqual(result.returncode, 0, result.stderr)
                output = result.stdout + result.stderr
                if adapter == "omp":
                    catalog = json.loads(result.stdout)
                    self.assertTrue(
                        any(
                            entry.get("provider") == "openrouter"
                            and entry.get("id") == "deepseek/deepseek-v4-flash"
                            for entry in catalog["models"]
                        )
                    )
                else:
                    self.assertIn("deepseek/deepseek-v4-flash", output)
                checked += 1
        if checked == 0:
            self.skipTest("no installed CLI can resolve a catalog without startup setup")

    def test_settings_are_retry_free_and_value_free(self):
        for adapter in ("prime", "pi", "omp"):
            settings = settings_json(adapter)
            parsed = json.loads(settings)
            self.assertFalse(parsed["retry"]["enabled"])
            self.assertEqual(parsed["retry"]["maxRetries"], 0)
            self.assertNotIn("api", settings.lower())
        omp = json.loads(settings_json("omp"))
        self.assertFalse(omp["retry"]["modelFallback"])
        self.assertEqual(omp["retry"]["fallbackChains"], {})
        self.assertEqual(
            mint_environment(mint_base_url=MINT_GATEWAY_BASE_URL)["OPENROUTER_API_KEY"],
            MINT_OPENROUTER_MARKER,
        )
        self.assertNotIn(
            "sk-", json.dumps(mint_environment(mint_base_url=MINT_GATEWAY_BASE_URL))
        )


    def test_setup_is_idempotent_and_never_installs_over_network(self):
        expected = {
            "prime_agent.py": ("prime-agent", "prime-agent"),
            "pi_agent.py": ("@earendil-works/pi-coding-agent", "pi"),
            "omp_agent.py": ("@oh-my-pi/pi-coding-agent", "omp"),
        }
        for filename, names in expected.items():
            source = (ROOT / filename).read_text()
            for name in names:
                self.assertIn(name, source)
            self.assertNotIn("apt-get", source)
            self.assertNotIn("curl", source)
            self.assertNotIn("bun add", source)
            self.assertNotIn("npm install", source)

    def test_install_checks_pinned_binary_and_uploads_guard(self):
        class Environment:
            def __init__(self):
                self.uploads = []

            async def upload_file(self, source, destination):
                self.uploads.append((source.name, destination))

        for adapter_class in adapter_classes():
            with self.subTest(adapter=adapter_class.name()):
                agent = adapter_class(
                    logs_dir=Path(tempfile.gettempdir()),
                    composition="native_default",
                    mint_base_url=MINT_GATEWAY_BASE_URL,
                )
                environment = Environment()
                commands = []
                roots = []

                async def fake_exec(environment, *, command, env=None):
                    commands.append(command)

                async def fake_root(environment, command):
                    roots.append(command)

                agent.exec_as_agent = fake_exec
                agent.exec_as_root = fake_root
                asyncio.run(agent.install(environment))
                self.assertTrue(any("command -v" in command for command in commands))
                self.assertTrue(any(agent.BINARY_NAME in command for command in commands))
                self.assertTrue(any(agent.DEFAULT_VERSION in command for command in commands))
                self.assertIn(("process_guard.py", "/usr/local/bin/crucible-process-guard"), environment.uploads)
                if adapter_class.name() == "prime":
                    self.assertIn(("prime_kernel_wrapper.sh", PRIME_KERNEL_WRAPPER), environment.uploads)
                    self.assertTrue(any("--unshare-user --uid 0 --gid 0 --unshare-net" in command for command in commands))
                self.assertTrue(roots)


if __name__ == "__main__":
    unittest.main()
