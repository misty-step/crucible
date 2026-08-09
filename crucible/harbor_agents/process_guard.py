#!/usr/bin/env python3
"""Bound one adapter process and attest the observed JSONL stream."""

from __future__ import annotations

import argparse
import ctypes
import json
import os
import selectors
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import Any


TURN_TYPES = {"message_end", "turn_end", "assistant"}
MAX_CAPTURE_BYTES = 1024 * 1024
CAPTURE_FAILURE_CODE = "output_limit_exceeded"
MINT_GATEWAY_BASE_URL = "http://mint-gateway:4949/proxy/https/openrouter.ai/api/v1"
MINT_OPENROUTER_MARKER = "__mint.openrouter.default__"
PROVIDER_POLICY_REFUSAL = "No endpoints available matching your guardrail restrictions and data policy"


def _objects(event: dict[str, Any]):
    yield event
    for key in ("message", "data", "result"):
        value = event.get(key)
        if isinstance(value, dict):
            yield value


def _turn_key(event: dict[str, Any]) -> str:
    message = event.get("message") or event
    return str(message.get("id") or json.dumps(message, sort_keys=True, separators=(",", ":")))


def _is_assistant_turn(event: dict[str, Any], completed: set[str]) -> bool:
    if event.get("type") not in TURN_TYPES:
        return False
    for value in _objects(event):
        if value.get("role") == "assistant":
            if event.get("type") == "message_end":
                completed.add(_turn_key(event))
                return True
            if event.get("type") == "turn_end":
                key = _turn_key(event)
                if key in completed:
                    return False
                completed.add(key)
                return True
            if any(key in value for key in ("stopReason", "stop_reason", "usage")):
                completed.add(_turn_key(event))
                return True
    return False


def _provider(value: dict[str, Any]) -> object:
    return value.get("provider") or value.get("providerId") or value.get("provider_id")


def _identity(event: dict[str, Any]) -> str | None:
    for value in _objects(event):
        model = value.get("model") or value.get("modelId") or value.get("model_id")
        provider = _provider(value)
        if model:
            model = str(model)
            if provider and not model.startswith(f"{provider}/"):
                return f"{provider}/{model}"
            return model
    return None


def _effort(event: dict[str, Any]) -> str | None:
    for value in _objects(event):
        for key in (
            "effort",
            "reasoningEffort",
            "reasoning_effort",
            "thinkingLevel",
            "thinking_level",
        ):
            effort = value.get(key)
            if isinstance(effort, str) and effort:
                return effort
        if event.get("type") in {"thinking_level_changed", "thinking_level_change"}:
            effort = value.get("level")
            if isinstance(effort, str) and effort:
                return effort
        reasoning = value.get("reasoning")
        if isinstance(reasoning, dict):
            effort = reasoning.get("effort")
            if isinstance(effort, str) and effort:
                return effort
    return None


def _fallback_marker(event: dict[str, Any]) -> bool:
    for value in _objects(event):
        for key in ("fallback", "fallback_used", "resolvedModelIsFallback", "model_fallback"):
            marker = value.get(key)
            if marker is True or (isinstance(marker, dict) and marker):
                return True
    return False

def _provider_error(event: dict[str, Any]) -> str | None:
    generic_error = False
    for value in _objects(event):
        if value.get("role") != "assistant":
            continue
        if not any(
            str(value.get(key, "")).lower() == "error"
            for key in ("stopReason", "stop_reason", "finishReason", "finish_reason")
        ):
            continue
        generic_error = True
        if (
            str(_provider(value) or "").casefold() == "openrouter"
            and any(
                isinstance(value.get(key), str)
                and PROVIDER_POLICY_REFUSAL.casefold() in value[key].casefold()
                for key in ("errorMessage", "error_message")
            )
        ):
            return "provider_policy_refused"
    return "provider_error" if generic_error else None




def _enable_subreaper() -> None:
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


def _descendant_pids(parent: int) -> set[int]:
    children: dict[int, set[int]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            status = (entry / "status").read_text(encoding="utf-8")
            parent_line = next(line for line in status.splitlines() if line.startswith("PPid:"))
            children.setdefault(int(parent_line.split()[1]), set()).add(int(entry.name))
        except (OSError, StopIteration, ValueError):
            continue
    descendants: set[int] = set()
    pending = list(children.get(parent, ()))
    while pending:
        child = pending.pop()
        if child in descendants:
            continue
        descendants.add(child)
        pending.extend(children.get(child, ()))
    return descendants


def _signal_pids(pids: set[int], sig: int) -> None:
    for pid in pids:
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass


def _reap_children() -> None:
    while True:
        try:
            pid, _ = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid == 0:
            return

def _kill_group(process: subprocess.Popen[str], sig: int) -> None:
    try:
        os.killpg(process.pid, sig)
    except ProcessLookupError:
        pass


def _terminate(process: subprocess.Popen[str], preexisting_children: set[int]) -> None:
    descendants = {process.pid, *_descendant_pids(process.pid)}
    _signal_pids(descendants, signal.SIGTERM)
    _kill_group(process, signal.SIGTERM)
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        main_done = process.poll() is not None
        if main_done:
            _reap_children()
        descendants.update(_descendant_pids(os.getpid()) - preexisting_children)
        if main_done and not any(Path(f"/proc/{pid}").exists() for pid in descendants):
            return
        time.sleep(0.02)
    descendants.update(_descendant_pids(os.getpid()) - preexisting_children)
    _signal_pids(descendants, signal.SIGKILL)
    _kill_group(process, signal.SIGKILL)
    if process.poll() is None:
        process.wait(timeout=2)
    _reap_children()
def _safe_identity(value: str | None) -> str | None:
    if value is None or MINT_OPENROUTER_MARKER in value:
        return None
    return value

def _preflight(args: argparse.Namespace) -> tuple[str | None, bool, bool]:
    observed_endpoint = os.environ.get("OPENROUTER_BASE_URL")
    endpoint_verified = observed_endpoint == MINT_GATEWAY_BASE_URL
    if observed_endpoint is None:
        return "provider_endpoint_missing", False, False
    if getattr(args, "expected_base_url", None) != MINT_GATEWAY_BASE_URL or not endpoint_verified:
        return "provider_endpoint_mismatch", endpoint_verified, False
    observed_marker = os.environ.get("OPENROUTER_API_KEY")
    if observed_marker is None:
        return "credential_marker_missing", True, False
    if observed_marker != MINT_OPENROUTER_MARKER:
        return "credential_marker_mismatch", True, False
    return None, True, True


def _attestation_record(
    args: argparse.Namespace,
    transcript: Path,
    attestation: Path,
    values: dict[str, Any],
) -> dict[str, Any]:
    return {
        "schema_version": "crucible.adapter_attestation.v1",
        "adapter": args.adapter,
        "composition": args.composition,
        "expected_identity": _safe_identity(args.expected_identity) or None,
        "version": args.version,
        "tool_manifest_digest": args.tool_manifest_digest,
        "tool_manifest_source": (
            "versioned_native_default"
            if args.composition == "native_default"
            else "requested_allowlist"
        ),
        "config_digest": args.config_digest,
        "capture_limit_bytes": args.max_capture_bytes,
        "transcript_path": str(transcript),
        "attestation_path": str(attestation),
        "failure_code": values["reason"],
        **values,
    }


def run(args: argparse.Namespace, command: list[str]) -> int:
    transcript = Path(args.transcript)
    preexisting_children = _descendant_pids(os.getpid())
    attestation = Path(args.attestation)
    transcript.parent.mkdir(parents=True, exist_ok=True)
    attestation.parent.mkdir(parents=True, exist_ok=True)
    max_capture_bytes = args.max_capture_bytes
    preflight_reason, endpoint_verified, marker_verified = _preflight(args)
    if preflight_reason:
        transcript.write_bytes(b"")
        record = _attestation_record(
            args,
            transcript,
            attestation,
            {
                "provider_endpoint": MINT_GATEWAY_BASE_URL if endpoint_verified else None,
                "credential_marker_verified": marker_verified,
                "provider_route": None,
                "observed_identities": [],
                "observed_efforts": [],
                "effort": None,
                "effort_source": None,
                "turn_count": 0,
                "timeout_seconds": args.timeout_seconds,
                "fallback_count": 0,
                "status": "failed",
                "reason": preflight_reason,
                "exit_code": 125,
                "captured_stream_bytes": 0,
                "transcript_bytes": 0,
                "capture_overflow": False,
                "diagnostic": None,
                "elapsed_seconds": 0.0,
            },
        )
        attestation.write_text(json.dumps(record, sort_keys=True) + "\n", encoding="utf-8")
        return 125
    turn_count = 0
    fallback_count = 0
    completed_messages: set[str] = set()
    observed_identities: set[str] = set()
    observed_efforts: set[str] = set()
    reason: str | None = None
    capture_overflow = False
    stream_bytes = 0
    transcript_bytes = 0
    started = time.monotonic()
    _enable_subreaper()
    process = subprocess.Popen(
        command,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=False,
        bufsize=0,
        start_new_session=True,
    )
    selector = selectors.DefaultSelector()
    assert process.stdout is not None
    selector.register(process.stdout, selectors.EVENT_READ)
    pending = bytearray()

    def mark_capture_overflow() -> None:
        nonlocal capture_overflow, reason
        capture_overflow = True
        reason = reason or CAPTURE_FAILURE_CODE

    def emit(raw: bytes, inspect: bool) -> None:
        nonlocal turn_count, fallback_count, reason, transcript_bytes
        line = raw.decode("utf-8", errors="replace").replace(
            MINT_OPENROUTER_MARKER,
            "[redacted]",
        )
        serialized = line.encode("utf-8")
        available = max_capture_bytes - transcript_bytes
        if len(serialized) > available:
            serialized = serialized[: max(available, 0)].decode("utf-8", errors="ignore").encode("utf-8")
            mark_capture_overflow()
        output.write(serialized)
        output.flush()
        transcript_bytes += len(serialized)
        stdout = getattr(sys.stdout, "buffer", None)
        if stdout is not None:
            stdout.write(serialized)
            stdout.flush()
        else:
            sys.stdout.write(serialized.decode("utf-8", errors="replace"))
            sys.stdout.flush()
        if not inspect or capture_overflow:
            return
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            return
        if not isinstance(event, dict):
            return
        provider_reason = _provider_error(event)
        if provider_reason:
            reason = reason or provider_reason
            return
        if _fallback_marker(event):
            fallback_count += 1
            reason = reason or "fallback_detected"
        identity = _identity(event)
        if identity:
            observed_identities.add(identity)
            if args.composition != "native_default" and args.expected_identity and identity != args.expected_identity:
                fallback_count += 1
                reason = reason or "identity_mismatch"
        effort = _effort(event)
        if effort:
            observed_efforts.add(effort)
            if args.composition != "native_default" and args.reasoning_level and effort != args.reasoning_level:
                fallback_count += 1
                reason = reason or "effort_mismatch"
        if _is_assistant_turn(event, completed_messages):
            turn_count += 1
            if turn_count > args.turn_limit:
                reason = reason or "turn_limit_exceeded"

    def feed(data: bytes, inspect: bool) -> None:
        nonlocal stream_bytes
        remaining = max_capture_bytes - stream_bytes
        bounded = data[: max(remaining, 0)]
        stream_bytes += len(bounded)
        pending.extend(bounded)
        while True:
            try:
                end = pending.index(10)
            except ValueError:
                break
            line = bytes(pending[: end + 1])
            del pending[: end + 1]
            emit(line, inspect)
            if reason:
                return
        if len(bounded) < len(data):
            mark_capture_overflow()

    with transcript.open("wb") as output:
        while True:
            ready = selector.select(0 if process.poll() is not None else 0.2)
            for key, _ in ready:
                chunk = os.read(key.fileobj.fileno(), min(65536, max_capture_bytes + 1))
                if not chunk:
                    selector.unregister(key.fileobj)
                    continue
                feed(chunk, True)
                if reason:
                    break
            if reason:
                _terminate(process, preexisting_children)
                break
            if process.poll() is not None and not ready:
                if selector.select(0.05):
                    continue
                break
            if time.monotonic() - started >= args.timeout_seconds:
                reason = "timeout"
                _terminate(process, preexisting_children)
                break

        selector.close()
        process.stdout.close()
        if pending:
            emit(bytes(pending), False)
    _terminate(process, preexisting_children)
    return_code = process.wait()
    native = args.composition == "native_default"
    if reason is None and return_code == 0:
        if native:
            if not observed_identities:
                reason = "native_identity_missing"
            elif len(observed_identities) > 1:
                reason = "native_identity_mixed"
            elif not next(iter(observed_identities)).startswith("openrouter/"):
                reason = "provider_route_mismatch"
        elif args.expected_identity and not observed_identities:
            reason = "identity_missing"
    if reason == "timeout":
        exit_code = 124
    elif reason:
        exit_code = 125
    else:
        exit_code = return_code
    timeout_value = int(args.timeout_seconds) if args.timeout_seconds.is_integer() else args.timeout_seconds
    resolved_identity = next(iter(observed_identities)) if len(observed_identities) == 1 else None
    resolved_observed_effort = next(iter(observed_efforts)) if len(observed_efforts) == 1 else None
    resolved_effort = resolved_observed_effort
    record = _attestation_record(
        args,
        transcript,
        attestation,
        {
            "provider_endpoint": MINT_GATEWAY_BASE_URL,
            "credential_marker_verified": True,
            "provider_route": _safe_identity(resolved_identity if native else args.provider_route) or None,
            "observed_identities": sorted(identity for identity in observed_identities if _safe_identity(identity)),
            "observed_efforts": sorted(observed_efforts),
            "effort": resolved_effort,
            "effort_source": "observed_jsonl" if resolved_observed_effort else None,
            "turn_count": turn_count,
            "timeout_seconds": timeout_value,
            "fallback_count": fallback_count,
            "status": "passed" if reason is None and return_code == 0 else "failed",
            "reason": reason,
            "exit_code": exit_code,
            "captured_stream_bytes": stream_bytes,
            "transcript_bytes": transcript_bytes,
            "capture_overflow": capture_overflow,
            "diagnostic": (
                f"{CAPTURE_FAILURE_CODE}: bounded stdout/stderr prefix is in {transcript}"
                if capture_overflow
                else None
            ),
            "elapsed_seconds": round(time.monotonic() - started, 3),
        },
    )
    attestation.write_text(json.dumps(record, sort_keys=True) + "\n", encoding="utf-8")
    return exit_code


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--adapter", required=True)
    parser.add_argument("--transcript", required=True)
    parser.add_argument("--attestation", required=True)
    parser.add_argument("--composition", required=True)
    parser.add_argument("--expected-base-url", required=True)
    parser.add_argument("--provider-route", default="")
    parser.add_argument("--reasoning-level", dest="reasoning_level", default="")
    parser.add_argument("--version", required=True)
    parser.add_argument("--turn-limit", type=int, required=True)
    parser.add_argument("--max-capture-bytes", type=int, default=MAX_CAPTURE_BYTES)
    parser.add_argument("--timeout-seconds", type=float, required=True)
    parser.add_argument("--tool-manifest-digest", required=True)
    parser.add_argument("--config-digest", required=True)
    parser.add_argument("--expected-identity", default="")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if not 0 < args.max_capture_bytes <= MAX_CAPTURE_BYTES:
        parser.error(f"--max-capture-bytes must be between 1 and {MAX_CAPTURE_BYTES}")
    if not args.command or args.command[0] != "--":
        parser.error("a command is required after --")
    return run(args, args.command[1:])


if __name__ == "__main__":
    raise SystemExit(main())
