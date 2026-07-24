//! Bounded stdio transport for the v1 runner exchange envelope.
//!
//! The local driver is deliberately small and conservative. It supports only
//! the authorities it can enforce with the host process sandbox and refuses
//! every authority that would require a broker or container runtime.

use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crucible_core::{
    EvidenceReference, ExchangeError, ExchangeResultProvenance, ExchangeStatus, ExchangeUsage,
    NetworkAuthority, RunnerExchangeRequest, RunnerExchangeResult, RUNNER_EXCHANGE_RESULT_SCHEMA,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_CAPTURE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_INPUT_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TIMEOUT_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const TRANSCRIPT_RELATIVE: &str = ".crucible/runner-transcript.json";
const ISOLATION_DIR: &str = ".crucible";
const AMBIENT_CREDENTIALS: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "CANARY_API_KEY",
    "CANARY_INGEST_KEY",
    "CRUCIBLE_SERVE_TOKEN",
];

#[derive(Debug)]
struct StorageLimitExceeded;
impl std::fmt::Display for StorageLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("storage limit exceeded while writing driver evidence")
    }
}
impl std::error::Error for StorageLimitExceeded {}

#[derive(Debug)]
struct StorageBudget {
    limit: u64,
    used: u64,
}
impl StorageBudget {
    fn new(limit: u64, used: u64) -> Result<Self> {
        if used > limit {
            bail!(StorageLimitExceeded);
        }
        Ok(Self { limit, used })
    }
    fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.used)
    }
    fn commit(&mut self, bytes: u64) -> Result<()> {
        let next = self
            .used
            .checked_add(bytes)
            .ok_or_else(|| anyhow::anyhow!(StorageLimitExceeded))?;
        if next > self.limit {
            bail!(StorageLimitExceeded);
        }
        self.used = next;
        Ok(())
    }
}

struct BudgetWriter<'a, W> {
    inner: W,
    budget: &'a mut StorageBudget,
}
impl<'a, W: Write> Write for BudgetWriter<'a, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() as u64 > self.budget.remaining() {
            return Err(io::Error::other(StorageLimitExceeded));
        }
        let written = self.inner.write(buffer)?;
        self.budget
            .commit(written as u64)
            .map_err(io::Error::other)?;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn storage_limit_bytes(storage_mb: u32) -> Result<u64> {
    u64::from(storage_mb)
        .checked_mul(1024 * 1024)
        .ok_or_else(|| anyhow::anyhow!(StorageLimitExceeded))
}
fn is_storage_limit_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<StorageLimitExceeded>().is_some())
}

/// Execute one stdin request, pass the exact request/result pair to `persist`,
/// then print exactly one result envelope.
pub fn execute_stdio_with<F>(
    root: &Path,
    executable_override: Option<&Path>,
    persist: F,
) -> Result<()>
where
    F: FnOnce(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    let request_wire = match read_stdin_bounded(MAX_REQUEST_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            let request = fallback_request();
            let result = fallback_failure(
                &request,
                "malformed_request",
                format!("reading request from stdin failed: {error}"),
                json!({}),
            );
            return persist_and_emit(&request, result, persist);
        }
    };
    let request: RunnerExchangeRequest = match serde_json::from_slice(&request_wire) {
        Ok(request) => request,
        Err(error) => {
            let request = fallback_request();
            let result = fallback_failure(
                &request,
                "malformed_request",
                "stdin is not a runner exchange request JSON object".to_string(),
                json!({"parse_error": error.to_string()}),
            );
            return persist_and_emit(&request, result, persist);
        }
    };
    if let Err(errors) = request.validate() {
        let result = refusal_result(
            &request,
            "invalid_request",
            "request does not conform to the exchange contract",
            json!({"validation": errors}),
            Instant::now(),
            None,
            Vec::new(),
        );
        return persist_and_emit(&request, result, persist);
    }

    let result = match execute_request(root, executable_override, &request) {
        Ok(result) => result,
        Err(error) => refusal_result(
            &request,
            "driver_error",
            error.to_string(),
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ),
    };
    persist_and_emit(&request, result, persist)
}

fn persist_and_emit<F>(
    request: &RunnerExchangeRequest,
    result: RunnerExchangeResult,
    persist: F,
) -> Result<()>
where
    F: FnOnce(&RunnerExchangeRequest, &RunnerExchangeResult) -> Result<()>,
{
    persist(request, &result)?;
    emit_result(result)
}

fn emit_result(result: RunnerExchangeResult) -> Result<()> {
    serde_json::to_writer_pretty(std::io::stdout(), &result)
        .context("serializing runner exchange result")?;
    println!();
    if result.status == ExchangeStatus::Success {
        Ok(())
    } else {
        bail!("runner exchange finished with status {:?}", result.status)
    }
}

fn fallback_request() -> RunnerExchangeRequest {
    let zero_digest = format!("sha256:{}", "0".repeat(64));
    RunnerExchangeRequest {
        schema_version: crucible_core::RUNNER_EXCHANGE_REQUEST_SCHEMA.to_string(),
        exchange_id: "unknown".to_string(),
        task_id: "unknown".to_string(),
        adapter: crucible_core::AdapterIdentity {
            name: "unknown".to_string(),
            version: "0".to_string(),
            digest: zero_digest.clone(),
        },
        candidate: crucible_core::CandidateIdentity {
            kind: crucible_core::CandidateKind::Deterministic,
            harness: "unknown".to_string(),
            harness_version: "0".to_string(),
            model: None,
            prompt_hash: None,
            reasoning_effort: None,
            toolset_hash: None,
        },
        capabilities: vec!["stdio".to_string()],
        input: crucible_core::ExchangeInput {
            workspace: ".".to_string(),
            instruction: None,
            context: Vec::new(),
            digest: zero_digest,
        },
        authority: crucible_core::ExchangeAuthority {
            filesystem_roots: vec![".".to_string()],
            network: NetworkAuthority::Deny,
            allowed_hosts: Vec::new(),
            credential_refs: Vec::new(),
        },
        limits: crucible_core::ExchangeLimits {
            timeout_ms: 1,
            max_output_bytes: 1,
            cpu_millicores: 1,
            memory_mb: 1,
            storage_mb: 1,
        },
        provenance: crucible_core::ExchangeRequestProvenance {
            repo: "unknown".to_string(),
            git_sha: "0".repeat(40),
            invocation_id: "unknown".to_string(),
        },
        trust: crucible_core::ExchangeTrustRequirements {
            required_evidence_kinds: Vec::new(),
            require_transcript: false,
            require_usage: false,
            require_cost: false,
            require_response_model: false,
        },
        adapter_payload: Value::Null,
        extra: BTreeMap::new(),
    }
}

fn fallback_failure(
    request: &RunnerExchangeRequest,
    code: &str,
    message: String,
    detail: Value,
) -> RunnerExchangeResult {
    failure_result(
        request,
        ExchangeStatus::Refused,
        code,
        message,
        detail,
        FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: None,
            evidence: Vec::new(),
        },
    )
}

fn execute_request(
    root: &Path,
    executable_override: Option<&Path>,
    request: &RunnerExchangeRequest,
) -> Result<RunnerExchangeResult> {
    if let Err(error) = refuse_ambient_credentials() {
        return Ok(refusal_result(
            request,
            "ambient_credentials_refused",
            error.to_string(),
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if request.authority.network == NetworkAuthority::Allowlist {
        return Ok(refusal_result(
            request,
            "network_allowlist_refused",
            "network allowlists require a brokered host policy; the local sandbox cannot enforce host names",
            json!({"allowed_hosts": request.authority.allowed_hosts}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if request.authority.network == NetworkAuthority::Anonymous {
        return Ok(refusal_result(
            request,
            "anonymous_network_refused",
            "the local single-process driver supports only denied network authority",
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if !sandbox_available() {
        return Ok(refusal_result(
            request,
            "sandbox_unavailable",
            "the local driver requires the macOS sandbox-exec backend",
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if !request.authority.credential_refs.is_empty() {
        return Ok(refusal_result(
            request,
            "credential_authority_refused",
            "credential references require a broker; the local driver never resolves credentials",
            json!({"credential_refs": request.authority.credential_refs}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if request.limits.timeout_ms > MAX_TIMEOUT_MS {
        return Ok(refusal_result(
            request,
            "timeout_limit_unenforceable",
            format!("timeout_ms exceeds the local driver limit of {MAX_TIMEOUT_MS}"),
            json!({"timeout_ms": request.limits.timeout_ms}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if request.limits.max_output_bytes > MAX_CAPTURE_BYTES {
        return Ok(refusal_result(
            request,
            "output_limit_unenforceable",
            format!("max_output_bytes exceeds the driver cap of {MAX_CAPTURE_BYTES}"),
            json!({"max_output_bytes": request.limits.max_output_bytes}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }

    let root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing exchange root {}", root.display()))?;
    let workspace = match resolve_existing_declared_path(&root, &request.input.workspace) {
        Ok(path) => path,
        Err(error) => {
            return Ok(refusal_result(
                request,
                "filesystem_authority_refused",
                error.to_string(),
                json!({"workspace": request.input.workspace}),
                Instant::now(),
                None,
                Vec::new(),
            ))
        }
    };
    if !workspace.is_dir() {
        return Ok(refusal_result(
            request,
            "workspace_missing",
            "declared workspace must exist and be a directory",
            json!({"workspace": request.input.workspace}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    let authority_roots = match request
        .authority
        .filesystem_roots
        .iter()
        .map(|raw| resolve_existing_declared_path(&root, raw))
        .collect::<Result<Vec<_>>>()
    {
        Ok(roots) => roots,
        Err(error) => {
            return Ok(refusal_result(
                request,
                "filesystem_authority_refused",
                error.to_string(),
                json!({"filesystem_roots": request.authority.filesystem_roots}),
                Instant::now(),
                None,
                Vec::new(),
            ))
        }
    };
    if authority_roots.len() != 1 || authority_roots[0] != workspace {
        return Ok(refusal_result(
            request,
            "filesystem_authority_refused",
            "the local driver requires exactly the declared workspace as its filesystem authority",
            json!({"workspace": workspace, "filesystem_roots": request.authority.filesystem_roots}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if let Err(error) = workspace_size(&workspace) {
        return Ok(refusal_result(
            request,
            "filesystem_authority_refused",
            format!("workspace contains an unsafe filesystem entry: {error}"),
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    let storage_limit = match storage_limit_bytes(request.limits.storage_mb) {
        Ok(limit) => limit,
        Err(error) => {
            return Ok(refusal_result(
                request,
                "storage_limit_exceeded",
                error.to_string(),
                json!({}),
                Instant::now(),
                None,
                Vec::new(),
            ));
        }
    };
    if workspace_size(&workspace)? > storage_limit {
        return Ok(refusal_result(
            request,
            "storage_limit_exceeded",
            format!(
                "workspace already exceeds {} MiB storage limit",
                request.limits.storage_mb
            ),
            json!({}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    let isolation_root = workspace.join(ISOLATION_DIR);
    match std::fs::symlink_metadata(&isolation_root) {
        Ok(_) => {
            return Ok(refusal_result(
                request,
                "workspace_not_fresh",
                "declared workspace already contains driver state; use a fresh workspace",
                json!({"path": isolation_root}),
                Instant::now(),
                None,
                Vec::new(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("checking workspace isolation state"),
    }

    let (executable, args) =
        match configured_command(request, executable_override, &root, &workspace) {
            Ok(command) => command,
            Err(error) => {
                return Ok(refusal_result(
                    request,
                    "authority_refused",
                    format!("configured executable refused: {error}"),
                    json!({}),
                    Instant::now(),
                    None,
                    Vec::new(),
                ));
            }
        };
    if !executable.starts_with(&workspace) {
        return Ok(refusal_result(
            request,
            "executable_authority_escape",
            "configured executable is outside the declared workspace",
            json!({"executable": executable}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    if let Err(error) =
        verify_declared_digest(&request.input.digest, &input_snapshot_digest(&workspace)?)
    {
        return Ok(refusal_result(
            request,
            "input_digest_mismatch",
            error.to_string(),
            json!({"declared": request.input.digest}),
            Instant::now(),
            None,
            Vec::new(),
        ));
    }
    let isolation = prepare_isolated_environment(&workspace)?;
    let mut invocation_artifacts = InvocationArtifacts::new(&workspace.join(ISOLATION_DIR))?;
    let executable_snapshot = match snapshot_executable(&executable, &request.adapter.digest) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return Ok(refusal_result(
                request,
                "executable_digest_mismatch",
                error.to_string(),
                json!({"declared": request.adapter.digest, "executable": executable}),
                Instant::now(),
                None,
                Vec::new(),
            ));
        }
    };
    let started_at = OffsetDateTime::now_utc();
    let started = Instant::now();
    let mut command = build_command(
        request,
        &executable_snapshot.path,
        &args,
        &workspace,
        &executable_snapshot.directory.0,
    )?;
    command
        .current_dir(&workspace)
        .env_clear()
        .env("HOME", &isolation.home)
        .env("USERPROFILE", &isolation.home)
        .env("XDG_CONFIG_HOME", &isolation.config)
        .env("XDG_DATA_HOME", &isolation.data)
        .env("XDG_CACHE_HOME", &isolation.cache)
        .env("XDG_STATE_HOME", &isolation.state)
        .env("TMPDIR", &isolation.tmp)
        .env("TMP", &isolation.tmp)
        .env("TEMP", &isolation.tmp)
        .env("AWS_CONFIG_FILE", isolation.config.join("aws-config"))
        .env(
            "AWS_SHARED_CREDENTIALS_FILE",
            isolation.config.join("aws-credentials"),
        )
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("NETRC", "/dev/null")
        .env("DOCKER_CONFIG", &isolation.config)
        .env("KUBECONFIG", isolation.config.join("kubeconfig"))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(failure_result(
                request,
                ExchangeStatus::ExecutionError,
                "spawn_error",
                format!(
                    "spawning configured executable {} failed: {error}",
                    executable.display()
                ),
                json!({"executable": executable}),
                FailureExecution {
                    started_at: None,
                    finished_at: None,
                    exit_code: None,
                    evidence: Vec::new(),
                },
            ));
        }
    };
    let stdout = child.stdout.take().context("capturing runner stdout")?;
    let stderr = child.stderr.take().context("capturing runner stderr")?;
    let output_total = Arc::new(AtomicU64::new(0));
    let output_exceeded = Arc::new(AtomicBool::new(false));
    let stdout_receiver = spawn_capture(
        stdout,
        request.limits.max_output_bytes as usize,
        Arc::clone(&output_total),
        Arc::clone(&output_exceeded),
    );
    let stderr_receiver = spawn_capture(
        stderr,
        request.limits.max_output_bytes as usize,
        Arc::clone(&output_total),
        Arc::clone(&output_exceeded),
    );

    let outcome = wait_bounded(
        &mut child,
        request.limits.timeout_ms,
        u64::from(request.limits.cpu_millicores),
        u64::from(request.limits.memory_mb),
        storage_limit,
        &workspace,
        &output_exceeded,
    )?;
    let status = outcome.status;
    let exit_code = outcome.exit_code;
    let timed_out = outcome.reason == WaitStopReason::Timeout;
    let memory_exceeded = outcome.reason == WaitStopReason::MemoryLimit;
    let cpu_exceeded = outcome.reason == WaitStopReason::CpuLimit;
    let storage_exceeded = outcome.reason == WaitStopReason::StorageLimit;
    let monitor_unavailable = outcome.reason == WaitStopReason::MonitorUnavailable;
    let stdout_capture = receive_capture(stdout_receiver, "stdout");
    let stderr_capture = receive_capture(stderr_receiver, "stderr");
    let elapsed = elapsed_ms(started);
    let finished_at = OffsetDateTime::now_utc();
    let capture_error = stdout_capture
        .diagnostic
        .clone()
        .or(stderr_capture.diagnostic.clone());

    if monitor_unavailable {
        return Ok(failure_result(
            request,
            ExchangeStatus::Refused,
            "resource_monitor_unavailable",
            "the local driver could not observe process-group resource bounds".to_string(),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if memory_exceeded {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "memory_limit_exceeded",
            format!(
                "configured executable exceeded {} MiB memory limit",
                request.limits.memory_mb
            ),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if cpu_exceeded {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "cpu_limit_exceeded",
            format!(
                "configured executable exceeded its {}m cumulative CPU-time budget",
                request.limits.cpu_millicores
            ),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if storage_exceeded {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "storage_limit_exceeded",
            format!(
                "workspace exceeded {} MiB storage limit",
                request.limits.storage_mb
            ),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if timed_out {
        return Ok(failure_result(
            request,
            ExchangeStatus::Timeout,
            "timeout",
            format!(
                "configured executable exceeded {}ms",
                request.limits.timeout_ms
            ),
            json!({"exit_code": exit_code, "stdout": diagnostic(&stdout_capture), "stderr": diagnostic(&stderr_capture)}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if stdout_capture.exceeded
        || stderr_capture.exceeded
        || output_total.load(Ordering::Acquire) > request.limits.max_output_bytes
    {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "output_limit_exceeded",
            format!(
                "runner output exceeded {} bytes",
                request.limits.max_output_bytes
            ),
            json!({"exit_code": exit_code, "stdout_bytes": stdout_capture.total_bytes, "stderr_bytes": stderr_capture.total_bytes}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if let Some(error) = capture_error {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "pipe_capture_error",
            "runner output pipes did not close cleanly after process-group cleanup".to_string(),
            json!({"exit_code": exit_code, "detail": error}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if workspace_size(&workspace)? > storage_limit {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "storage_limit_exceeded",
            format!(
                "workspace exceeded {} MiB storage limit",
                request.limits.storage_mb
            ),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if !status.success() {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "process_exit",
            "configured executable exited unsuccessfully".to_string(),
            json!({"exit_code": exit_code, "stdout": diagnostic(&stdout_capture), "stderr": diagnostic(&stderr_capture)}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }

    let mut result: RunnerExchangeResult = match serde_json::from_slice(&stdout_capture.bytes) {
        Ok(result) => result,
        Err(error) => {
            return Ok(failure_result(
                request,
                ExchangeStatus::MalformedOutput,
                "malformed_output",
                "configured executable did not emit one runner exchange result JSON object"
                    .to_string(),
                json!({"parse_error": error.to_string(), "stdout": diagnostic(&stdout_capture)}),
                FailureExecution {
                    started_at: Some(started_at),
                    finished_at: Some(finished_at),
                    exit_code,
                    evidence: Vec::new(),
                },
            ));
        }
    };
    result.provenance.started_at = started_at
        .format(&Rfc3339)
        .context("formatting process start")?;
    result.provenance.finished_at = finished_at
        .format(&Rfc3339)
        .context("formatting process finish")?;
    if let Some(usage) = result.usage.as_mut() {
        usage.latency_ms = elapsed;
    }
    let mut prevalidation_request = request.clone();
    prevalidation_request.trust.require_transcript = false;
    prevalidation_request
        .trust
        .required_evidence_kinds
        .retain(|kind| kind != "transcript");
    if let Err(errors) = result.validate_against(&prevalidation_request) {
        return Ok(failure_result(
            request,
            ExchangeStatus::MalformedOutput,
            "invalid_result",
            "runner output does not conform to the request envelope".to_string(),
            json!({"validation": errors, "exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    let (transcript_evidence, mut storage_budget) = if result.status == ExchangeStatus::Success {
        let workspace_bytes = workspace_size(&workspace)?;
        if storage_exceeded || workspace_bytes > storage_limit {
            return Ok(failure_result(
                request,
                ExchangeStatus::ExecutionError,
                "storage_limit_exceeded",
                format!(
                    "workspace exceeded {} MiB storage limit",
                    request.limits.storage_mb
                ),
                json!({"exit_code": exit_code}),
                FailureExecution {
                    started_at: Some(started_at),
                    finished_at: Some(finished_at),
                    exit_code,
                    evidence: Vec::new(),
                },
            ));
        }
        let mut budget = StorageBudget::new(storage_limit, workspace_bytes)?;
        let transcript_path = workspace.join(TRANSCRIPT_RELATIVE);
        let transcript = match write_transcript_bounded(
            &transcript_path,
            &stdout_capture.bytes,
            &stderr_capture.bytes,
            &mut budget,
        ) {
            Ok(()) => Some(transcript_reference(&root, &transcript_path)),
            Err(error) => {
                let (code, status) = if is_storage_limit_error(&error) {
                    ("storage_limit_exceeded", ExchangeStatus::ExecutionError)
                } else {
                    ("transcript_unavailable", ExchangeStatus::ExecutionError)
                };
                return Ok(failure_result(
                    request,
                    status,
                    code,
                    error.to_string(),
                    json!({"exit_code": exit_code}),
                    FailureExecution {
                        started_at: Some(started_at),
                        finished_at: Some(finished_at),
                        exit_code,
                        evidence: Vec::new(),
                    },
                ));
            }
        };
        (transcript, budget)
    } else {
        (
            None,
            StorageBudget {
                limit: storage_limit,
                used: 0,
            },
        )
    };
    if result.status != ExchangeStatus::Success {
        result.output = None;
        result.evidence.clear();
    }
    if result.status == ExchangeStatus::Success
        && result.usage.is_none()
        && request.trust.require_usage
    {
        return Ok(failure_result(
            request,
            ExchangeStatus::MalformedOutput,
            "missing_usage",
            "successful runner output omitted required usage".to_string(),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if result.status == ExchangeStatus::Success
        && request.trust.require_transcript
        && transcript_evidence.is_none()
    {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "transcript_unavailable",
            "the driver could not persist the required transcript".to_string(),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if let Some(transcript) = transcript_evidence.clone() {
        result.evidence.retain(|item| item.kind != "transcript");
        result.evidence.push(transcript);
    }
    result
        .extra
        .insert("exit_code".to_string(), json!(exit_code));
    result
        .extra
        .insert("requested_model".to_string(), requested_model(request));
    result.extra.insert(
        "served_model".to_string(),
        result
            .provenance
            .response_model
            .clone()
            .map_or(Value::Null, Value::String),
    );

    if let Err(error) = snapshot_result_evidence(
        &root,
        &workspace,
        &authority_roots,
        &mut result,
        &mut storage_budget,
    ) {
        let storage_error = is_storage_limit_error(&error);
        return Ok(failure_result(
            request,
            if storage_error {
                ExchangeStatus::ExecutionError
            } else {
                ExchangeStatus::MalformedOutput
            },
            if storage_error {
                "storage_limit_exceeded"
            } else {
                "invalid_evidence"
            },
            if storage_error {
                format!(
                    "sealed evidence exceeded {} MiB storage limit",
                    request.limits.storage_mb
                )
            } else {
                "runner evidence could not be sealed into the driver snapshot".to_string()
            },
            json!({"validation": error.to_string(), "exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if workspace_size(&workspace)? > storage_limit {
        return Ok(failure_result(
            request,
            ExchangeStatus::ExecutionError,
            "storage_limit_exceeded",
            format!(
                "sealed evidence exceeded {} MiB storage limit",
                request.limits.storage_mb
            ),
            json!({"exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if let Err(errors) = validate_result_files(&root, &workspace, &authority_roots, &result) {
        return Ok(failure_result(
            request,
            ExchangeStatus::MalformedOutput,
            "invalid_evidence",
            "runner output referenced missing, escaped, or incorrectly hashed evidence".to_string(),
            json!({"validation": errors.to_string(), "exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if let Err(errors) = result.validate_against(request) {
        return Ok(failure_result(
            request,
            ExchangeStatus::MalformedOutput,
            "invalid_result",
            "runner output does not conform to the request envelope".to_string(),
            json!({"validation": errors, "exit_code": exit_code}),
            FailureExecution {
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                exit_code,
                evidence: Vec::new(),
            },
        ));
    }
    if result.status == ExchangeStatus::Success {
        invocation_artifacts.keep();
    }
    Ok(result)
}

fn configured_command(
    request: &RunnerExchangeRequest,
    executable_override: Option<&Path>,
    root: &Path,
    workspace: &Path,
) -> Result<(PathBuf, Vec<String>)> {
    let payload = request
        .adapter_payload
        .as_object()
        .context("adapter_payload must be an object for process execution")?;
    let mut executable_raw = executable_override.map(|path| path.to_string_lossy().to_string());
    let mut args = payload
        .get("args")
        .or_else(|| payload.get("arguments"))
        .map(parse_args)
        .transpose()?
        .unwrap_or_default();
    if executable_raw.is_none() {
        if let Some(value) = payload.get("executable") {
            executable_raw = Some(
                value
                    .as_str()
                    .context("adapter_payload.executable must be a string")?
                    .to_string(),
            );
        } else if let Some(value) = payload.get("command") {
            match value {
                Value::String(command) => executable_raw = Some(command.clone()),
                Value::Array(parts) => {
                    let mut values = parts
                        .iter()
                        .map(|part| {
                            part.as_str()
                                .map(str::to_string)
                                .context("adapter_payload.command entries must be strings")
                        })
                        .collect::<Result<Vec<_>>>()?;
                    executable_raw = values.first().cloned();
                    if !values.is_empty() {
                        values.remove(0);
                    }
                    if args.is_empty() {
                        args = values;
                    }
                }
                _ => bail!("adapter_payload.command must be a string or string array"),
            }
        }
    }
    let executable_raw =
        executable_raw.context("adapter_payload must declare executable (or command)")?;
    reject_unsafe_argument(&executable_raw).context("configured executable")?;
    for arg in &args {
        reject_unsafe_argument(arg).context("configured argument")?;
    }
    let raw_path = Path::new(&executable_raw);
    if raw_path.is_absolute() {
        bail!("configured executable must be relative to the exchange root");
    }
    let root_candidate = root.join(raw_path);
    let workspace_candidate = workspace.join(raw_path);
    let candidate = if root_candidate.exists() {
        root_candidate
    } else {
        workspace_candidate
    };
    let executable = resolve_existing_path_no_symlink(&candidate, root)
        .with_context(|| format!("configured executable {executable_raw} does not exist"))?;
    if !executable.is_file() {
        bail!(
            "configured executable {} is not a file",
            executable.display()
        );
    }
    Ok((executable, args))
}

fn parse_args(value: &Value) -> Result<Vec<String>> {
    value
        .as_array()
        .context("adapter_payload.args must be an array")?
        .iter()
        .map(|part| {
            part.as_str()
                .map(str::to_string)
                .context("adapter_payload.args entries must be strings")
        })
        .collect()
}

fn reject_unsafe_argument(value: &str) -> Result<()> {
    if value.is_empty() || value.contains('\0') || value.chars().any(char::is_control) {
        bail!("configured command values must be non-empty and free of control characters");
    }
    let path = Path::new(value);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("configured command values cannot use absolute or parent-traversing paths");
    }
    Ok(())
}

fn resolve_existing_declared_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("declared path {raw:?} escapes the exchange root");
    }
    resolve_existing_path_no_symlink(&root.join(path), root)
}

fn resolve_existing_path_no_symlink(path: &Path, root: &Path) -> Result<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .context("path escapes exchange root")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("declared path contains a non-normal component");
        };
        current.push(name);
        let metadata = std::fs::symlink_metadata(&current)
            .with_context(|| format!("resolving declared path {}", current.display()))?;
        if metadata.file_type().is_symlink() {
            bail!("declared path contains a symlink: {}", current.display());
        }
    }
    let resolved = std::fs::canonicalize(&current)?;
    if !resolved.starts_with(root) {
        bail!("declared path escapes exchange root");
    }
    Ok(resolved)
}

fn build_command(
    request: &RunnerExchangeRequest,
    executable: &Path,
    args: &[String],
    workspace: &Path,
    executable_root: &Path,
) -> Result<Command> {
    let sandbox = sandbox_executable()
        .context("the local process driver has no enforcing sandbox backend")?;
    let profile = sandbox_profile(workspace, executable_root, request.authority.network);
    let mut command = Command::new(sandbox);
    command
        .args(["-p", profile.as_str(), "--"])
        .arg(executable)
        .args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let cpu_budget_ms = u64::from(request.limits.cpu_millicores)
            .saturating_mul(request.limits.timeout_ms)
            / 1_000;
        let cpu_seconds = cpu_budget_ms
            .saturating_add(999)
            .saturating_div(1_000)
            .max(1);
        let file_limit_bytes = storage_limit_bytes(request.limits.storage_mb)?;
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let cpu_limit = libc::rlimit {
                    rlim_cur: cpu_seconds,
                    rlim_max: cpu_seconds,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &cpu_limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let file_limit = libc::rlimit {
                    rlim_cur: file_limit_bytes,
                    rlim_max: file_limit_bytes,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &file_limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(command)
}
#[cfg(target_os = "macos")]
fn sandbox_executable() -> Option<&'static Path> {
    let path = Path::new("/usr/bin/sandbox-exec");
    path.is_file().then_some(path)
}

#[cfg(not(target_os = "macos"))]
fn sandbox_executable() -> Option<&'static Path> {
    None
}

fn sandbox_available() -> bool {
    sandbox_executable().is_some()
}
fn sandbox_profile(workspace: &Path, executable_root: &Path, network: NetworkAuthority) -> String {
    let workspace = sandbox_path(workspace);
    let executable_root = sandbox_path(executable_root);
    let mut profile = format!(
        "(version 1)\n(import \"system.sb\")\n(allow process*)\n(allow process-exec (subpath \"/bin\"))\n(allow process-exec (subpath \"/usr/bin\"))\n(allow process-exec (subpath \"/usr/sbin\"))\n(allow process-exec (subpath \"{executable_root}\"))\n(allow file-read* (subpath \"{executable_root}\"))\n(allow file-read* (subpath \"{workspace}\"))\n(allow file-write* (subpath \"{workspace}\"))\n(allow file-read* (subpath \"/private/var/select\"))\n(allow file-read* (subpath \"/bin\"))\n(allow file-read* (subpath \"/usr/bin\"))\n(deny file-read* (subpath \"/Users\"))\n(deny file-read* (subpath \"/private/etc\"))\n(deny file-read* (subpath \"/private/var/root\"))\n(deny file-read* (subpath \"/private/var/db\"))\n(deny file-read* (subpath \"/Volumes\"))\n",
    );
    // The broad user-home denial above also matches a workspace under /Users.
    // Regrant only the declared workspace after the denial so normal checkouts
    // remain executable without exposing sibling credential trees.
    profile.push_str(&format!(
        "(allow file-read* (subpath \"{workspace}\"))\n(allow file-write* (subpath \"{workspace}\"))\n"
    ));
    // A child that can fork and call setsid can escape process-group cleanup.
    // Local adapters are therefore single-process executables.
    profile.push_str("(deny process-fork)\n");
    if network == NetworkAuthority::Deny {
        profile.push_str("(deny network*)\n");
    }
    if network == NetworkAuthority::Anonymous {
        profile.push_str("(allow network-outbound)\n");
    }
    profile
}

fn sandbox_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

struct InvocationArtifacts {
    #[cfg(not(target_os = "macos"))]
    root: PathBuf,
    keep: bool,
    #[cfg(target_os = "macos")]
    parent: std::fs::File,
    #[cfg(target_os = "macos")]
    name: CString,
    #[cfg(target_os = "macos")]
    parent_mode: u32,
}

impl InvocationArtifacts {
    fn new(root: &Path) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        let (parent, name, parent_mode) = open_cleanup_root(root)?;
        Ok(Self {
            #[cfg(not(target_os = "macos"))]
            root: root.to_path_buf(),
            keep: false,
            #[cfg(target_os = "macos")]
            parent,
            #[cfg(target_os = "macos")]
            name,
            #[cfg(target_os = "macos")]
            parent_mode,
        })
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for InvocationArtifacts {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let _ = self
                .parent
                .set_permissions(std::fs::Permissions::from_mode(0o700));
            let _ = cleanup_entry_at(self.parent.as_raw_fd(), &self.name);
            let _ = self
                .parent
                .set_permissions(std::fs::Permissions::from_mode(self.parent_mode));
        }
        #[cfg(not(target_os = "macos"))]
        cleanup_invocation_artifacts(&self.root);
    }
}

#[cfg(target_os = "macos")]
fn open_cleanup_root(root: &Path) -> std::io::Result<(std::fs::File, CString, u32)> {
    let parent = root.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup root has no parent",
        )
    })?;
    let name = root.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "cleanup root has no name")
    })?;
    let parent_path = CString::new(parent.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup parent contains NUL",
        )
    })?;
    let name = CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cleanup name contains NUL",
        )
    })?;
    let fd = unsafe {
        libc::open(
            parent_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let parent = unsafe { std::fs::File::from_raw_fd(fd) };
    let parent_mode = parent.metadata()?.permissions().mode() & 0o777;
    Ok((parent, name, parent_mode))
}

#[cfg(target_os = "macos")]
fn cleanup_invocation_artifacts(root: &Path) {
    let Ok((parent, name, parent_mode)) = open_cleanup_root(root) else {
        return;
    };
    let _ = parent.set_permissions(std::fs::Permissions::from_mode(0o700));
    let _ = cleanup_entry_at(parent.as_raw_fd(), &name);
    let _ = parent.set_permissions(std::fs::Permissions::from_mode(parent_mode));
}

#[cfg(target_os = "macos")]
fn cleanup_entry_at(parent_fd: libc::c_int, name: &CStr) -> std::io::Result<()> {
    // The process group is fully reaped before this cleanup runs, so no runner
    // can replace an entry between classification and permission repair. All
    // traversal and deletion after repair stays relative to held directory FDs.
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            parent_fd,
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(error);
    }
    let metadata = unsafe { metadata.assume_init() };
    if metadata.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return unlink_entry_at(parent_fd, name, 0);
    }
    const AT_SYMLINK_NOFOLLOW_ANY: libc::c_int = 0x0800;
    if unsafe { libc::fchmodat(parent_fd, name.as_ptr(), 0o700, AT_SYMLINK_NOFOLLOW_ANY) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let directory_fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if directory_fd < 0 {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ELOOP) | Some(libc::ENOTDIR)
        ) {
            return unlink_entry_at(parent_fd, name, 0);
        }
        return Err(error);
    }
    let directory = unsafe { std::fs::File::from_raw_fd(directory_fd) };
    let iterator_fd = unsafe { libc::dup(directory.as_raw_fd()) };
    if iterator_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(iterator_fd) };
    if stream.is_null() {
        unsafe {
            libc::close(iterator_fd);
        }
        return Err(std::io::Error::last_os_error());
    }

    let mut first_error = None;
    loop {
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        let child = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if child.to_bytes() == b"." || child.to_bytes() == b".." {
            continue;
        }
        if let Err(error) = cleanup_entry_at(directory.as_raw_fd(), child) {
            first_error.get_or_insert(error);
        }
    }
    unsafe {
        libc::closedir(stream);
    }
    drop(directory);
    if let Err(error) = unlink_entry_at(parent_fd, name, libc::AT_REMOVEDIR) {
        first_error.get_or_insert(error);
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(target_os = "macos")]
fn unlink_entry_at(parent_fd: libc::c_int, name: &CStr, flags: libc::c_int) -> std::io::Result<()> {
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn cleanup_invocation_artifacts(root: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(root) else {
        return;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        let _ = std::fs::remove_file(root);
        return;
    }
    if std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).is_err() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            cleanup_invocation_artifacts(&entry.path());
        }
    }
    let _ = std::fs::remove_dir(root);
}

#[cfg(not(unix))]
fn cleanup_invocation_artifacts(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
}

struct IsolatedEnvironment {
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    cache: PathBuf,
    state: PathBuf,
    tmp: PathBuf,
}

fn prepare_isolated_environment(workspace: &Path) -> Result<IsolatedEnvironment> {
    let root = workspace.join(ISOLATION_DIR);
    ensure_no_symlink_path(&root, workspace)?;
    let mut cleanup = InvocationArtifacts::new(&root)?;
    let environment = IsolatedEnvironment {
        home: root.join("home"),
        config: root.join("config"),
        data: root.join("data"),
        cache: root.join("cache"),
        state: root.join("state"),
        tmp: root.join("tmp"),
    };
    for directory in [
        &environment.home,
        &environment.config,
        &environment.data,
        &environment.cache,
        &environment.state,
        &environment.tmp,
    ] {
        ensure_no_symlink_path(directory, workspace)?;
        std::fs::create_dir_all(directory).with_context(|| {
            format!("creating isolated runner directory {}", directory.display())
        })?;
    }
    cleanup.keep();
    Ok(environment)
}

struct ExecutableSnapshot {
    path: PathBuf,
    directory: DriverTempDir,
}

struct DriverTempDir(PathBuf);

impl Drop for DriverTempDir {
    fn drop(&mut self) {
        cleanup_invocation_artifacts(&self.0);
    }
}

fn snapshot_executable(source: &Path, declared_digest: &str) -> Result<ExecutableSnapshot> {
    let mut source_options = std::fs::OpenOptions::new();
    source_options.read(true);
    #[cfg(unix)]
    source_options.custom_flags(libc::O_NOFOLLOW);
    let mut source_file = source_options
        .open(source)
        .with_context(|| format!("opening configured executable {}", source.display()))?;
    if !source_file.metadata()?.is_file() {
        bail!("configured executable is not a regular file");
    }

    let snapshot_dir = create_driver_temp_dir()?;
    let snapshot = snapshot_dir.0.join("executable");
    let mut snapshot_options = std::fs::OpenOptions::new();
    snapshot_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        snapshot_options.custom_flags(libc::O_NOFOLLOW).mode(0o500);
    }
    let mut snapshot_file = snapshot_options.open(&snapshot)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = source_file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        snapshot_file.write_all(&buffer[..count])?;
    }
    snapshot_file.sync_all()?;
    drop(snapshot_file);
    verify_declared_digest(declared_digest, &format!("{:x}", hasher.finalize()))?;
    verify_declared_digest(declared_digest, &sha256_file(&snapshot)?)?;
    #[cfg(unix)]
    std::fs::set_permissions(&snapshot_dir.0, std::fs::Permissions::from_mode(0o500))?;

    Ok(ExecutableSnapshot {
        path: snapshot,
        directory: snapshot_dir,
    })
}

fn create_driver_temp_dir() -> Result<DriverTempDir> {
    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..32 {
        let suffix = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "crucible-runner-adapter-{}-{suffix}",
            std::process::id()
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                #[cfg(unix)]
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
                return Ok(DriverTempDir(std::fs::canonicalize(path)?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("creating driver-owned adapter directory"),
        }
    }
    bail!("could not allocate a driver-owned adapter directory")
}

fn ensure_no_symlink_path(path: &Path, root: &Path) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .context("isolation path escapes workspace")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("isolation path contains a non-normal component");
        };
        current.push(name);
        if let Ok(metadata) = std::fs::symlink_metadata(&current) {
            if metadata.file_type().is_symlink() {
                bail!("path contains a symlink: {}", current.display());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitStopReason {
    Completed,
    OutputLimit,
    Timeout,
    MemoryLimit,
    CpuLimit,
    StorageLimit,
    MonitorUnavailable,
}

struct WaitOutcome {
    status: ExitStatus,
    exit_code: Option<i32>,
    reason: WaitStopReason,
}

impl WaitOutcome {
    fn new(status: ExitStatus, reason: WaitStopReason) -> Self {
        let exit_code = status.code();
        Self {
            status,
            exit_code,
            reason,
        }
    }
}

fn wait_bounded(
    child: &mut Child,
    timeout_ms: u64,
    cpu_millicores: u64,
    memory_limit_mb: u64,
    storage_limit_bytes: u64,
    workspace: &Path,
    output_exceeded: &AtomicBool,
) -> Result<WaitOutcome> {
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(timeout_ms))
        .context("timeout arithmetic overflow")?;
    let memory_limit_bytes = memory_limit_mb.saturating_mul(1024 * 1024);
    let cpu_budget_ms = cpu_millicores.saturating_mul(timeout_ms) / 1_000;
    let mut missing_monitor = 0u8;
    loop {
        if let Some((status, final_snapshot)) = try_wait_with_usage(child)? {
            let reason = if final_snapshot.rss_bytes > memory_limit_bytes {
                WaitStopReason::MemoryLimit
            } else if final_snapshot.cpu_ms > cpu_budget_ms.max(1) {
                WaitStopReason::CpuLimit
            } else {
                match workspace_size(workspace) {
                    Ok(bytes) if bytes > storage_limit_bytes => WaitStopReason::StorageLimit,
                    Ok(_) => WaitStopReason::Completed,
                    Err(_) => WaitStopReason::MonitorUnavailable,
                }
            };
            return Ok(WaitOutcome::new(status, reason));
        }
        if output_exceeded.load(Ordering::Acquire) {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::OutputLimit));
        }
        let Some(snapshot) = process_group_snapshot(child.id()) else {
            missing_monitor = missing_monitor.saturating_add(1);
            if missing_monitor >= 10 {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::MonitorUnavailable));
            }
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        missing_monitor = 0;
        if snapshot.rss_bytes > memory_limit_bytes {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::MemoryLimit));
        }
        if snapshot.cpu_ms > cpu_budget_ms.max(1) {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::CpuLimit));
        }
        match workspace_size(workspace) {
            Ok(bytes) if bytes > storage_limit_bytes => {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::StorageLimit));
            }
            Ok(_) => {}
            Err(_) => {
                let status = terminate_process_group(child)?;
                return Ok(WaitOutcome::new(status, WaitStopReason::MonitorUnavailable));
            }
        }
        if Instant::now() >= deadline {
            let status = terminate_process_group(child)?;
            return Ok(WaitOutcome::new(status, WaitStopReason::Timeout));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn try_wait_with_usage(child: &mut Child) -> Result<Option<(ExitStatus, ProcessSnapshot)>> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        let mut status = 0;
        let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
        let waited = unsafe {
            libc::wait4(
                child.id() as libc::pid_t,
                &mut status,
                libc::WNOHANG,
                &mut usage,
            )
        };
        if waited == 0 {
            return Ok(None);
        }
        if waited < 0 {
            return Err(std::io::Error::last_os_error()).context("waiting for runner usage");
        }
        let user_ms = timeval_ms(usage.ru_utime);
        let system_ms = timeval_ms(usage.ru_stime);
        #[cfg(target_os = "macos")]
        let rss_bytes = usage.ru_maxrss.max(0) as u64;
        #[cfg(not(target_os = "macos"))]
        let rss_bytes = (usage.ru_maxrss.max(0) as u64).saturating_mul(1024);
        Ok(Some((
            ExitStatus::from_raw(status),
            ProcessSnapshot {
                rss_bytes,
                cpu_ms: user_ms.saturating_add(system_ms),
            },
        )))
    }
    #[cfg(not(unix))]
    {
        Ok(child.try_wait()?.map(|status| {
            (
                status,
                ProcessSnapshot {
                    rss_bytes: 0,
                    cpu_ms: 0,
                },
            )
        }))
    }
}

#[cfg(unix)]
fn timeval_ms(value: libc::timeval) -> u64 {
    (value.tv_sec.max(0) as u64)
        .saturating_mul(1_000)
        .saturating_add((value.tv_usec.max(0) as u64) / 1_000)
}

fn terminate_process_group(child: &mut Child) -> Result<ExitStatus> {
    kill_process_tree(child.id());
    kill_process_group(child.id());
    let _ = child.kill();
    child
        .wait()
        .context("waiting for terminated runner process")
}

fn kill_process_tree(root: u32) {
    #[cfg(unix)]
    {
        let Ok(output) = Command::new("ps").args(["-axo", "pid=,ppid="]).output() else {
            return;
        };
        let Ok(text) = String::from_utf8(output.stdout) else {
            return;
        };
        let mut parents = vec![root];
        let mut descendants = Vec::new();
        for _ in 0..32 {
            let mut changed = false;
            for line in text.lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.len() != 2 {
                    continue;
                }
                let (Ok(pid), Ok(ppid)) = (fields[0].parse::<u32>(), fields[1].parse::<u32>())
                else {
                    continue;
                };
                if parents.contains(&ppid) && !parents.contains(&pid) {
                    parents.push(pid);
                    descendants.push(pid);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for pid in descendants.into_iter().rev() {
            unsafe {
                let _ = libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

struct ProcessSnapshot {
    rss_bytes: u64,
    cpu_ms: u64,
}

fn process_group_snapshot(pid: u32) -> Option<ProcessSnapshot> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,pgid=,rss=,cputime="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut found = false;
    let mut rss_bytes = 0u64;
    let mut cpu_ms = 0u64;
    for line in String::from_utf8(output.stdout).ok()?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let Ok(group) = fields[1].parse::<u32>() else {
            continue;
        };
        if group != pid {
            continue;
        }
        found = true;
        rss_bytes = rss_bytes.saturating_add(fields[2].parse::<u64>().ok()?.saturating_mul(1024));
        cpu_ms = cpu_ms.saturating_add(parse_cpu_time_ms(fields[3])?);
    }
    found.then_some(ProcessSnapshot { rss_bytes, cpu_ms })
}

fn parse_cpu_time_ms(value: &str) -> Option<u64> {
    let fields: Vec<_> = value.split(':').collect();
    let (hours, minutes, seconds) = match fields.as_slice() {
        [minutes, seconds] => (0u64, minutes.parse::<u64>().ok()?, *seconds),
        [hours, minutes, seconds] => (
            hours.parse::<u64>().ok()?,
            minutes.parse::<u64>().ok()?,
            *seconds,
        ),
        _ => return None,
    };
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let fraction_digits = fraction.chars().take(3).collect::<String>();
    let fraction_value = fraction_digits
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(10u64.pow(3u32.saturating_sub(fraction_digits.len() as u32)));
    Some(
        hours
            .saturating_mul(3_600_000)
            .saturating_add(minutes.saturating_mul(60_000))
            .saturating_add(whole.parse::<u64>().ok()?.saturating_mul(1_000))
            .saturating_add(fraction_value),
    )
}

fn read_stdin_bounded(max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take((max as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max {
        bail!("stdin request exceeds {max} bytes");
    }
    Ok(bytes)
}

struct Captured {
    bytes: Vec<u8>,
    total_bytes: u64,
    exceeded: bool,
    diagnostic: Option<String>,
}

impl Captured {
    fn failed(message: &str) -> Self {
        Self {
            bytes: Vec::new(),
            total_bytes: 0,
            exceeded: false,
            diagnostic: Some(message.to_string()),
        }
    }
}

fn spawn_capture<R: Read + Send + 'static>(
    reader: R,
    max: usize,
    output_total: Arc<AtomicU64>,
    output_exceeded: Arc<AtomicBool>,
) -> Receiver<Captured> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(read_stream_bounded(
            reader,
            max,
            output_total,
            output_exceeded,
        ));
    });
    receiver
}

fn receive_capture(receiver: Receiver<Captured>, stream: &str) -> Captured {
    receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or_else(|_| {
            Captured::failed(&format!(
                "{stream} pipe did not close after process-group cleanup"
            ))
        })
}

fn read_stream_bounded<R: Read>(
    mut reader: R,
    max: usize,
    output_total: Arc<AtomicU64>,
    output_exceeded: Arc<AtomicBool>,
) -> Captured {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut total = 0u64;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                let aggregate = output_total
                    .fetch_add(n as u64, Ordering::AcqRel)
                    .saturating_add(n as u64);
                if bytes.len() < max {
                    bytes.extend_from_slice(&buffer[..(max - bytes.len()).min(n)]);
                }
                if aggregate > max as u64 {
                    output_exceeded.store(true, Ordering::Release);
                    return Captured {
                        bytes,
                        total_bytes: total,
                        exceeded: true,
                        diagnostic: None,
                    };
                }
            }
            Err(error) => {
                return Captured {
                    bytes,
                    total_bytes: total,
                    exceeded: false,
                    diagnostic: Some(error.to_string()),
                }
            }
        }
    }
    Captured {
        bytes,
        total_bytes: total,
        exceeded: output_exceeded.load(Ordering::Acquire),
        diagnostic: None,
    }
}

fn diagnostic(captured: &Captured) -> String {
    captured.diagnostic.clone().unwrap_or_else(|| {
        String::from_utf8_lossy(&captured.bytes)
            .chars()
            .take(MAX_DIAGNOSTIC_BYTES)
            .collect()
    })
}
fn elapsed_ms(started: Instant) -> u64 {
    started
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
        .max(1)
}

#[cfg(test)]
fn write_transcript(path: &Path, stdout: &[u8], stderr: &[u8]) -> Result<()> {
    let mut budget = StorageBudget {
        limit: u64::MAX,
        used: 0,
    };
    write_transcript_bounded(path, stdout, stderr, &mut budget)
}

fn write_transcript_bounded(
    path: &Path,
    stdout: &[u8],
    stderr: &[u8],
    budget: &mut StorageBudget,
) -> Result<()> {
    let workspace = path
        .parent()
        .and_then(Path::parent)
        .context("transcript path has no workspace")?;
    let parent = path.parent().context("transcript path has no parent")?;
    ensure_no_symlink_path(parent, workspace)?;
    std::fs::create_dir_all(parent)?;
    ensure_no_symlink_path(path, workspace)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW).mode(0o400);
    let file = options.open(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))?;
    let mut writer = BudgetWriter {
        inner: file,
        budget,
    };
    serde_json::to_writer(
        &mut writer,
        &json!({
            "stdout": String::from_utf8_lossy(stdout),
            "stderr": String::from_utf8_lossy(stderr),
            "stdout_bytes_b64": base64_encode(stdout),
            "stderr_bytes_b64": base64_encode(stderr),
        }),
    )?;
    writer.write_all(b"\n")?;
    writer.inner.sync_all()?;
    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        output.push(TABLE[(first >> 2) as usize] as char);
        output.push(TABLE[((first & 0x03) << 4 | second >> 4) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((second & 0x0f) << 2 | third >> 6) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

fn transcript_reference(root: &Path, path: &Path) -> EvidenceReference {
    EvidenceReference {
        kind: "transcript".to_string(),
        path: path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/"),
        sha256: sha256_file(path).unwrap_or_else(|_| "0".repeat(64)),
        media_type: "application/json".to_string(),
    }
}

fn snapshot_result_evidence(
    root: &Path,
    workspace: &Path,
    authority_roots: &[PathBuf],
    result: &mut RunnerExchangeResult,
    budget: &mut StorageBudget,
) -> Result<()> {
    let snapshot_dir = workspace.join(ISOLATION_DIR).join("evidence");
    ensure_no_symlink_path(&snapshot_dir, workspace)?;
    std::fs::create_dir_all(&snapshot_dir)?;
    let mut path_mapping = BTreeMap::new();
    let mut created_snapshots = BTreeMap::<String, PathBuf>::new();
    for evidence in &mut result.evidence {
        if evidence.sha256.len() != 64
            || !evidence
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            bail!("evidence {} has an invalid sha256", evidence.path);
        }
        let source = resolve_existing_declared_path(root, &evidence.path)?;
        if !source.starts_with(workspace)
            || !authority_roots
                .iter()
                .any(|authority| source.starts_with(authority))
        {
            bail!("evidence {} is outside filesystem authority", evidence.path);
        }
        let original_path = evidence.path.clone();
        let snapshot = snapshot_dir.join(&evidence.sha256);
        if !created_snapshots.contains_key(&evidence.sha256) {
            let mut source_options = std::fs::OpenOptions::new();
            source_options.read(true);
            #[cfg(unix)]
            source_options.custom_flags(libc::O_NOFOLLOW);
            let mut source_file = source_options.open(&source)?;
            if !source_file.metadata()?.is_file() {
                bail!("evidence {} is not a regular file", evidence.path);
            }
            let mut snapshot_options = std::fs::OpenOptions::new();
            snapshot_options.write(true).create_new(true);
            #[cfg(unix)]
            snapshot_options.custom_flags(libc::O_NOFOLLOW).mode(0o400);
            let mut snapshot_file = snapshot_options.open(&snapshot)?;
            #[cfg(unix)]
            std::fs::set_permissions(&snapshot, std::fs::Permissions::from_mode(0o400))?;
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let count = source_file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                budget.commit(count as u64)?;
                if let Err(error) = snapshot_file.write_all(&buffer[..count]) {
                    let _ = std::fs::remove_file(&snapshot);
                    return Err(error.into());
                }
                hasher.update(&buffer[..count]);
            }
            snapshot_file.sync_all()?;
            let actual = format!("{:x}", hasher.finalize());
            if actual != evidence.sha256 {
                let _ = std::fs::remove_file(&snapshot);
                bail!(
                    "evidence {} digest mismatch: expected {}, got {actual}",
                    evidence.path,
                    evidence.sha256
                );
            }
            created_snapshots.insert(evidence.sha256.clone(), snapshot.clone());
        }
        let sealed_path = snapshot
            .strip_prefix(root)
            .unwrap_or(&snapshot)
            .to_string_lossy()
            .replace('\\', "/");
        evidence.path.clone_from(&sealed_path);
        path_mapping.insert(original_path, sealed_path);
    }
    if let Some(output) = result.output.as_mut() {
        let sealed = path_mapping
            .get(&output.primary_artifact)
            .context("primary artifact has no sealed evidence entry")?;
        output.primary_artifact.clone_from(sealed);
    }
    Ok(())
}

fn validate_result_files(
    root: &Path,
    workspace: &Path,
    authority_roots: &[PathBuf],
    result: &RunnerExchangeResult,
) -> Result<()> {
    let mut errors = Vec::new();
    for evidence in &result.evidence {
        let path = match resolve_existing_declared_path(root, &evidence.path) {
            Ok(path) => path,
            Err(error) => {
                errors.push(error.to_string());
                continue;
            }
        };
        if !authority_roots
            .iter()
            .any(|authority| path.starts_with(authority))
        {
            errors.push(format!(
                "evidence {} is outside filesystem authority",
                evidence.path
            ));
            continue;
        }
        if !path.starts_with(workspace) {
            errors.push(format!(
                "evidence {} is outside supplied workspace",
                evidence.path
            ));
            continue;
        }
        match sha256_file(&path) {
            Ok(actual) if actual == evidence.sha256 => {}
            Ok(actual) => errors.push(format!(
                "evidence {} digest mismatch: expected {}, got {actual}",
                evidence.path, evidence.sha256
            )),
            Err(error) => errors.push(error.to_string()),
        }
    }
    if result.status == ExchangeStatus::Success {
        let Some(output) = &result.output else {
            errors.push("success has no output".to_string());
            return finish_file_validation(errors);
        };
        let artifact = match resolve_existing_declared_path(root, &output.primary_artifact) {
            Ok(path) => path,
            Err(error) => {
                errors.push(error.to_string());
                return finish_file_validation(errors);
            }
        };
        if !authority_roots
            .iter()
            .any(|authority| artifact.starts_with(authority))
        {
            errors.push("primary artifact is outside filesystem authority".to_string());
        }
        if !artifact.starts_with(workspace) {
            errors.push("primary artifact is outside supplied workspace".to_string());
        }
    }
    finish_file_validation(errors)
}

fn finish_file_validation(errors: Vec<String>) -> Result<()> {
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening evidence {}", path.display()))?;
    sha256_reader(&mut file)
}

fn sha256_reader(reader: &mut impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn input_snapshot_digest(workspace: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"crucible.runner-input.v1\n");
    let mut total = 0u64;
    collect_snapshot_entries(workspace, workspace, &mut hasher, &mut total)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn collect_snapshot_entries(
    path: &Path,
    workspace: &Path,
    hasher: &mut Sha256,
    total: &mut u64,
) -> Result<()> {
    let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if path == workspace && entry.file_name() == ISOLATION_DIR {
            continue;
        }
        let child = entry.path();
        let metadata = std::fs::symlink_metadata(&child)?;
        if metadata.file_type().is_symlink() {
            bail!("workspace contains a symlink: {}", child.display());
        }
        let relative = child
            .strip_prefix(workspace)
            .unwrap_or(&child)
            .to_string_lossy()
            .replace('\\', "/");
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        if metadata.is_dir() {
            hasher.update([1]);
            hasher.update([0]);
            collect_snapshot_entries(&child, workspace, hasher, total)?;
        } else if metadata.is_file() {
            hasher.update([2]);
            let mut file = std::fs::File::open(&child)?;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                *total = total.saturating_add(n as u64);
                if *total > MAX_INPUT_SNAPSHOT_BYTES {
                    bail!("input snapshot exceeds {} bytes", MAX_INPUT_SNAPSHOT_BYTES);
                }
                hasher.update(&buffer[..n]);
            }
            hasher.update([0]);
        } else {
            bail!(
                "workspace contains a non-regular entry: {}",
                child.display()
            );
        }
    }
    Ok(())
}

fn workspace_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            bail!("workspace contains a symlink: {}", entry.path().display());
        }
        if metadata.is_dir() {
            total = total
                .checked_add(workspace_size(&entry.path())?)
                .context("workspace size overflow")?;
        } else if metadata.is_file() {
            total = total
                .checked_add(metadata.len())
                .context("workspace size overflow")?;
        } else {
            bail!(
                "workspace contains a non-regular entry: {}",
                entry.path().display()
            );
        }
    }
    Ok(total)
}

fn verify_declared_digest(declared: &str, actual_hex: &str) -> Result<()> {
    let expected = declared
        .strip_prefix("sha256:")
        .context("declared digest must use sha256 prefix")?;
    if expected != actual_hex {
        bail!("declared digest mismatch: expected sha256:{expected}, got sha256:{actual_hex}");
    }
    Ok(())
}

fn refuse_ambient_credentials() -> Result<()> {
    let present: Vec<_> = AMBIENT_CREDENTIALS
        .iter()
        .filter(|name| std::env::var_os(name).is_some())
        .copied()
        .collect();
    if present.is_empty() {
        Ok(())
    } else {
        bail!(
            "refusing ambient production credentials in process environment: {}",
            present.join(", ")
        )
    }
}

fn requested_model(request: &RunnerExchangeRequest) -> Value {
    request.candidate.model.as_ref().map_or(
        Value::Null,
        |model| json!({"provider": model.provider, "name": model.name}),
    )
}

struct FailureExecution {
    started_at: Option<OffsetDateTime>,
    finished_at: Option<OffsetDateTime>,
    exit_code: Option<i32>,
    evidence: Vec<EvidenceReference>,
}

fn refusal_result(
    request: &RunnerExchangeRequest,
    code: &str,
    message: impl Into<String>,
    detail: Value,
    _started: Instant,
    exit_code: Option<i32>,
    evidence: Vec<EvidenceReference>,
) -> RunnerExchangeResult {
    failure_result(
        request,
        ExchangeStatus::Refused,
        code,
        message.into(),
        detail,
        FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code,
            evidence,
        },
    )
}

fn failure_result(
    request: &RunnerExchangeRequest,
    status: ExchangeStatus,
    code: &str,
    message: String,
    detail: Value,
    execution: FailureExecution,
) -> RunnerExchangeResult {
    let FailureExecution {
        started_at,
        finished_at,
        exit_code,
        evidence: _evidence,
    } = execution;
    let now = OffsetDateTime::now_utc();
    let started_at = started_at.unwrap_or(now);
    let finished_at = finished_at.unwrap_or(now);
    let latency_ms = (finished_at - started_at)
        .whole_milliseconds()
        .try_into()
        .unwrap_or(1u64)
        .max(1);
    let mut extra = BTreeMap::new();
    extra.insert(
        "exit_code".to_string(),
        exit_code.map_or(Value::Null, |code| json!(code)),
    );
    extra.insert("requested_model".to_string(), requested_model(request));
    extra.insert("served_model".to_string(), Value::Null);
    RunnerExchangeResult {
        schema_version: RUNNER_EXCHANGE_RESULT_SCHEMA.to_string(),
        exchange_id: request.exchange_id.clone(),
        adapter: request.adapter.clone(),
        candidate: request.candidate.clone(),
        status,
        output: None,
        evidence: Vec::new(),
        usage: Some(ExchangeUsage {
            input_tokens: None,
            output_tokens: None,
            cache_tokens: None,
            cost_usd: None,
            latency_ms,
        }),
        error: Some(ExchangeError {
            code: code.to_string(),
            message,
            retryable: matches!(status, ExchangeStatus::Timeout)
                || code == "storage_limit_exceeded",
            detail,
        }),
        provenance: ExchangeResultProvenance {
            response_model: None,
            started_at: started_at
                .format(&Rfc3339)
                .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
            finished_at: finished_at
                .format(&Rfc3339)
                .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
        },
        adapter_payload: request.adapter_payload.clone(),
        extra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    static COUNTER: AtomicU32 = AtomicU32::new(0);
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_root(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "crucible-exchange-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        root
    }
    fn clean_environment() {
        for name in AMBIENT_CREDENTIALS {
            std::env::remove_var(name);
        }
    }
    fn make_executable(root: &Path, name: &str, body: &str) {
        let path = root.join("workspace").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).unwrap();
        }
    }
    fn valid_child_result(artifact: &str, content: &[u8]) -> String {
        let mut result: Value = serde_json::from_str(include_str!(
            "../../crucible-core/tests/fixtures/runner-exchange/generic-result.json"
        ))
        .unwrap();
        let mut hasher = Sha256::new();
        hasher.update(content);
        result["output"]["primary_artifact"] = json!(artifact);
        result["evidence"] = json!([{"kind":"final_state","path":artifact,"sha256":format!("{:x}", hasher.finalize()),"media_type":"text/plain"}]);
        serde_json::to_string(&result).unwrap()
    }
    fn request(root: &Path, executable: &str) -> RunnerExchangeRequest {
        let mut request: RunnerExchangeRequest = serde_json::from_str(include_str!(
            "../../crucible-core/tests/fixtures/runner-exchange/generic-request.json"
        ))
        .unwrap();
        request.authority.network = NetworkAuthority::Deny;
        request.authority.credential_refs.clear();
        request.authority.allowed_hosts.clear();
        request.input.workspace = "workspace".to_string();
        request.input.instruction = Some("workspace/task.txt".to_string());
        request.authority.filesystem_roots = vec!["workspace".to_string()];
        request.trust.require_cost = false;
        request.trust.require_response_model = false;
        request.adapter_payload = json!({"executable": executable, "args": []});
        std::fs::write(root.join("workspace/task.txt"), "task\n").unwrap();
        if let Ok(path) = resolve_existing_declared_path(
            &root.canonicalize().unwrap(),
            &format!("workspace/{executable}"),
        ) {
            request.adapter.digest = format!("sha256:{}", sha256_file(&path).unwrap());
        }
        request.input.digest = format!(
            "sha256:{}",
            input_snapshot_digest(&root.join("workspace")).unwrap()
        );
        request
    }

    #[test]
    fn process_success_emits_timing_models_usage_and_transcript_evidence() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("success");
        let content = b"done\n";
        make_executable(
            &root,
            "runner.sh",
            "printf 'done\\n' > final.txt\nwhile IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\"; done < result.json",
        );
        let mut request = request(&root, "runner.sh");
        let mut child: Value =
            serde_json::from_str(&valid_child_result("workspace/final.txt", content)).unwrap();
        child["adapter"]["digest"] = json!(request.adapter.digest);
        std::fs::write(
            root.join("workspace/result.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();
        request.input.digest = format!(
            "sha256:{}",
            input_snapshot_digest(&root.join("workspace")).unwrap()
        );
        request.trust.required_evidence_kinds =
            vec!["final_state".to_string(), "transcript".to_string()];
        request.trust.require_transcript = true;
        request.trust.require_usage = true;
        request.trust.require_cost = true;
        request.trust.require_response_model = true;
        let result = execute_request(&root, None, &request).unwrap();
        result
            .validate_against(&request)
            .expect("driver result conforms");
        assert_eq!(result.status, ExchangeStatus::Success);
        assert!(result.usage.as_ref().unwrap().latency_ms > 0);
        assert_eq!(result.extra["exit_code"], json!(0));
        assert_eq!(result.extra["served_model"], json!("example-model"));
        let sealed = result
            .output
            .as_ref()
            .expect("output")
            .primary_artifact
            .clone();
        assert!(sealed.contains("workspace/.crucible/evidence/"));
        std::fs::write(root.join("workspace/final.txt"), "tampered").unwrap();
        assert_eq!(std::fs::read(root.join(sealed)).unwrap(), content);
        let transcript = result
            .evidence
            .iter()
            .find(|e| e.kind == "transcript")
            .unwrap();
        let transcript_json: Value =
            serde_json::from_slice(&std::fs::read(root.join(&transcript.path)).unwrap()).unwrap();
        let mut expected_stdout = std::fs::read(root.join("workspace/result.json")).unwrap();
        expected_stdout.push(b'\n');
        assert_eq!(
            transcript_json["stdout_bytes_b64"],
            base64_encode(&expected_stdout)
        );
        assert_eq!(transcript_json["stderr_bytes_b64"], "");
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(root.join(&transcript.path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o400
        );
    }
    #[test]
    fn timeout_is_explicit_and_cleans_transcript_artifacts() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("timeout");
        make_executable(&root, "sleep.sh", "while :; do :; done");
        let mut request = request(&root, "sleep.sh");
        request.limits.timeout_ms = 100;
        request.limits.cpu_millicores = 1_000;
        let result = execute_request(&root, None, &request).unwrap();
        assert_eq!(result.status, ExchangeStatus::Timeout);
        assert_eq!(result.error.unwrap().code, "timeout");
        assert!(result.evidence.is_empty());
        assert!(!root.join("workspace/.crucible").exists());
    }
    #[test]
    fn malformed_child_output_is_explicit() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("malformed");
        make_executable(&root, "runner.sh", "printf 'not-json'");
        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
        assert_eq!(
            result.status,
            ExchangeStatus::MalformedOutput,
            "{:?}",
            result.error
        );
        assert_eq!(result.error.unwrap().code, "malformed_output");
        assert!(result.evidence.is_empty());
        assert!(!root.join("workspace/.crucible").exists());
    }
    #[test]
    fn authority_escape_is_refused_before_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("authority");
        make_executable(&root, "safe.sh", "printf escaped > ../escaped-marker");
        let result = execute_request(&root, None, &request(&root, "../escape.sh")).unwrap();
        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "authority_refused");
        assert!(!root.join("escaped-marker").exists());
    }
    #[test]
    fn ambient_credentials_are_refused_without_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        std::env::set_var("OPENROUTER_API_KEY", "ambient-test-value");
        let root = temp_root("ambient");
        make_executable(&root, "runner.sh", "printf spawned > marker.txt");
        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
        clean_environment();
        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "ambient_credentials_refused");
        assert!(!root.join("workspace/marker.txt").exists());
    }
    #[test]
    fn declared_input_and_executable_digests_are_verified_before_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("declared-digest");
        make_executable(&root, "runner.sh", "printf spawned > marker.txt");
        let mut input_bad = request(&root, "runner.sh");
        input_bad.input.digest = format!("sha256:{}", "0".repeat(64));
        let input_result = execute_request(&root, None, &input_bad).unwrap();
        assert_eq!(input_result.error.unwrap().code, "input_digest_mismatch");
        let mut executable_bad = request(&root, "runner.sh");
        executable_bad.adapter.digest = format!("sha256:{}", "0".repeat(64));
        let executable_result = execute_request(&root, None, &executable_bad).unwrap();
        assert_eq!(
            executable_result.error.unwrap().code,
            "executable_digest_mismatch"
        );
        assert!(!root.join("workspace/marker.txt").exists());
    }

    #[test]
    fn evidence_digest_mismatch_is_rejected() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("digest");
        make_executable(
            &root,
            "runner.sh",
            "printf 'done\\n' > final.txt\nwhile IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\"; done < result.json",
        );
        let mut child: Value = serde_json::from_str(include_str!(
            "../../crucible-core/tests/fixtures/runner-exchange/generic-result.json"
        ))
        .unwrap();
        child["output"]["primary_artifact"] = json!("workspace/final.txt");
        child["evidence"] = json!([{"kind":"final_state","path":"workspace/final.txt","sha256":"0000000000000000000000000000000000000000000000000000000000000000","media_type":"text/plain"}]);
        std::fs::write(
            root.join("workspace/result.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();
        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
        assert_eq!(result.status, ExchangeStatus::MalformedOutput);
        assert_eq!(result.error.unwrap().code, "invalid_result");
    }
    #[test]
    fn output_limit_is_enforced_while_process_runs() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("output-limit");
        make_executable(&root, "runner.sh", "while :; do printf x; done");
        let mut request = request(&root, "runner.sh");
        request.limits.max_output_bytes = 128;
        let result = execute_request(&root, None, &request).unwrap();
        assert_eq!(result.status, ExchangeStatus::ExecutionError);
        assert_eq!(result.error.unwrap().code, "output_limit_exceeded");
        assert!(result.evidence.is_empty());
        assert!(!root.join("workspace/.crucible").exists());
    }
    #[test]
    fn completed_process_cannot_hide_cpu_budget_overrun() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("cpu-final-observation");
        make_executable(
            &root,
            "runner.sh",
            "i=0; while [ \"$i\" -lt 200000 ]; do i=$((i + 1)); done",
        );
        let mut request = request(&root, "runner.sh");
        request.limits.timeout_ms = 10_000;
        request.limits.cpu_millicores = 1;

        let result = execute_request(&root, None, &request).unwrap();

        assert_eq!(result.status, ExchangeStatus::ExecutionError);
        assert_eq!(result.error.unwrap().code, "cpu_limit_exceeded");
    }
    #[test]
    fn transcript_write_is_valid_json_and_no_follow() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("transcript-safety");
        let target = root.join("outside-transcript");
        std::fs::write(&target, "keep").unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(workspace.join(".crucible")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, workspace.join(TRANSCRIPT_RELATIVE)).unwrap();
        #[cfg(not(unix))]
        std::fs::write(workspace.join(TRANSCRIPT_RELATIVE), "keep").unwrap();
        let path = workspace.join(TRANSCRIPT_RELATIVE);
        let write = write_transcript(&path, b"line\n\xff", b"err");
        #[cfg(unix)]
        assert!(write.is_err());
        #[cfg(unix)]
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        #[cfg(not(unix))]
        assert!(write.is_ok());
        #[cfg(not(unix))]
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap()
                ["stdout_bytes_b64"],
            "bGluZQr/"
        );
    }

    #[test]
    fn transcript_destination_is_exclusive_and_driver_owned() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("transcript-exclusive");
        let workspace = root.join("workspace");
        let path = workspace.join(TRANSCRIPT_RELATIVE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"keep").unwrap();
        let error = write_transcript(&path, b"new", b"").unwrap_err();
        assert!(error.to_string().contains("exist"));
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");

        let fresh = workspace.join(".crucible/fresh-transcript.json");
        write_transcript(&fresh, b"new", b"").unwrap();
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(fresh).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_repairs_read_only_invocation_artifacts() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = temp_root("cleanup-readonly");
        let artifacts = root.join("workspace/.crucible");
        std::fs::create_dir_all(artifacts.join("nested")).unwrap();
        std::fs::write(artifacts.join("nested/evidence"), b"partial").unwrap();
        std::fs::set_permissions(
            artifacts.join("nested/evidence"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        std::fs::set_permissions(
            artifacts.join("nested"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(0o000)).unwrap();

        cleanup_invocation_artifacts(&artifacts);

        assert!(!artifacts.exists());
    }

    #[test]
    fn aggregate_transcript_and_evidence_quota_is_typed_and_cleaned() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("aggregate-storage");
        let content = vec![0u8; 700 * 1024];
        make_executable(&root, "runner.sh", "while IFS= read -r line || [ -n \"$line\" ]; do printf \"%s\\n\" \"$line\"; done < result.json");
        let mut request = request(&root, "runner.sh");
        request.limits.storage_mb = 1;
        let mut child: Value =
            serde_json::from_str(&valid_child_result("workspace/final.bin", &content)).unwrap();
        child["adapter"]["digest"] = json!(request.adapter.digest);
        std::fs::write(
            root.join("workspace/result.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("workspace/final.bin"), &content).unwrap();
        request.input.digest = format!(
            "sha256:{}",
            input_snapshot_digest(&root.join("workspace")).unwrap()
        );

        let result = execute_request(&root, None, &request).unwrap();

        assert_eq!(result.status, ExchangeStatus::ExecutionError);
        assert_eq!(
            result.error.as_ref().unwrap().code,
            "storage_limit_exceeded",
            "error={:?}",
            result.error
        );
        assert!(result.error.as_ref().unwrap().retryable);
        assert!(result.evidence.is_empty());
        assert!(!root.join("workspace/.crucible").exists());
    }

    #[test]
    fn storage_budget_preserves_zero_and_overflow() {
        assert!(StorageBudget::new(0, 1).is_err());
        let mut budget = StorageBudget {
            limit: u64::MAX,
            used: u64::MAX - 1,
        };
        assert!(budget.commit(2).is_err());
    }

    #[test]
    fn preexisting_driver_state_is_refused_before_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("preexisting-driver-state");
        make_executable(&root, "runner.sh", "printf spawned > marker.txt");
        std::fs::create_dir_all(root.join("workspace/.crucible")).unwrap();
        std::fs::write(root.join("workspace/.crucible/config"), "stale").unwrap();

        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();

        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "workspace_not_fresh");
        assert!(!root.join("workspace/marker.txt").exists());
    }

    #[test]
    fn child_environment_is_workspace_local() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("env-isolation");
        make_executable(
            &root,
            "runner.sh",
            "printf '%s' \"$HOME\" > home-value.txt
printf '%s' \"$XDG_CONFIG_HOME\" > config-value.txt
printf not-json",
        );
        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
        assert_eq!(result.status, ExchangeStatus::MalformedOutput);
        let workspace = std::fs::canonicalize(root.join("workspace")).unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("home-value.txt")).unwrap(),
            workspace.join(".crucible/home").display().to_string()
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("config-value.txt")).unwrap(),
            workspace.join(".crucible/config").display().to_string()
        );
    }

    #[test]
    fn preexisting_workspace_symlink_is_refused_before_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("workspace-symlink");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir(root.join("workspace")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("workspace")).unwrap();
            let mut request: RunnerExchangeRequest = serde_json::from_str(include_str!(
                "../../crucible-core/tests/fixtures/runner-exchange/generic-request.json"
            ))
            .unwrap();
            request.input.workspace = "workspace".to_string();
            request.authority.filesystem_roots = vec!["workspace".to_string()];
            request.authority.network = NetworkAuthority::Deny;
            request.authority.allowed_hosts.clear();
            request.authority.credential_refs.clear();
            let result = execute_request(&root, None, &request).unwrap();
            assert_eq!(result.status, ExchangeStatus::Refused);
            assert_eq!(result.error.unwrap().code, "filesystem_authority_refused");
            assert!(!outside.join("task.txt").exists());
        }
    }
    #[test]
    fn repeated_invocations_keep_declared_workspaces_disjoint() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let first = temp_root("disjoint-a");
        let second = temp_root("disjoint-b");
        make_executable(
            &first,
            "runner.sh",
            "printf first > marker.txt
printf not-json",
        );
        make_executable(
            &second,
            "runner.sh",
            "printf second > marker.txt
printf not-json",
        );
        let first_result = execute_request(&first, None, &request(&first, "runner.sh")).unwrap();
        let second_result = execute_request(&second, None, &request(&second, "runner.sh")).unwrap();
        assert_eq!(first_result.status, ExchangeStatus::MalformedOutput);
        assert_eq!(second_result.status, ExchangeStatus::MalformedOutput);
        assert_eq!(
            std::fs::read_to_string(first.join("workspace/marker.txt")).unwrap(),
            "first"
        );
        assert_eq!(
            std::fs::read_to_string(second.join("workspace/marker.txt")).unwrap(),
            "second"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn workspace_under_users_remains_executable() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let current = std::env::current_dir().unwrap().canonicalize().unwrap();
        if !current.starts_with("/Users") {
            return;
        }
        let root = current.join("target/runner-exchange-users-workspace");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::fs::write(root.join("outside-secret.txt"), "secret").unwrap();
        make_executable(
            &root,
            "runner.sh",
            "if IFS= read -r _ < ../outside-secret.txt; then printf leaked > marker.txt; else printf denied > marker.txt; fi\nprintf not-json",
        );

        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();

        assert_eq!(
            result.status,
            ExchangeStatus::MalformedOutput,
            "{:?}",
            result.error
        );
        assert_eq!(
            std::fs::read_to_string(root.join("workspace/marker.txt")).unwrap(),
            "denied"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn forked_descendant_cannot_escape_runner_cleanup() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("fork-deny");
        make_executable(
            &root,
            "runner.sh",
            "(/bin/sh -c 'printf escaped > escaped-marker') &\nprintf not-json",
        );

        let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
        thread::sleep(Duration::from_millis(50));

        assert_ne!(result.status, ExchangeStatus::Success);
        assert!(!root.join("workspace/escaped-marker").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn deny_network_authority_blocks_loopback_connections() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let denied_root = temp_root("network-deny");
        std::fs::copy("/usr/bin/nc", denied_root.join("workspace/nc")).unwrap();
        let mut denied_request = request(&denied_root, "nc");
        denied_request.adapter_payload = json!({
            "executable": "nc",
            "args": ["-z", "127.0.0.1", port.to_string()]
        });
        denied_request.adapter.digest = format!(
            "sha256:{}",
            sha256_file(&denied_root.join("workspace/nc")).unwrap()
        );
        denied_request.input.digest = format!(
            "sha256:{}",
            input_snapshot_digest(&denied_root.join("workspace")).unwrap()
        );
        let denied = execute_request(&denied_root, None, &denied_request).unwrap();
        assert_eq!(denied.status, ExchangeStatus::ExecutionError);
        assert_eq!(denied.error.unwrap().code, "process_exit");
    }

    #[test]
    fn anonymous_network_is_refused_before_spawn() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("network-anonymous-refused");
        make_executable(&root, "runner.sh", "printf spawned > marker.txt");
        let mut request = request(&root, "runner.sh");
        request.authority.network = NetworkAuthority::Anonymous;

        let result = execute_request(&root, None, &request).unwrap();

        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "anonymous_network_refused");
        assert!(!root.join("workspace/marker.txt").exists());
    }

    #[test]
    fn network_authority_profile_matches_declared_mode() {
        let workspace = Path::new("/tmp/crucible-exchange-profile-workspace");
        let executable_root = Path::new("/tmp/crucible-runner-adapter-test");
        let deny = sandbox_profile(workspace, executable_root, NetworkAuthority::Deny);
        let anonymous = sandbox_profile(workspace, executable_root, NetworkAuthority::Anonymous);
        assert!(deny.contains("(deny network*)"));
        assert!(!deny.contains("(allow network-outbound)"));
        assert!(anonymous.contains("(allow network-outbound)"));
        assert!(!anonymous.contains("(deny network*)"));
        assert!(deny.contains("(deny process-fork)"));
        assert!(anonymous.contains("(deny process-fork)"));
        assert!(deny.contains("/tmp/crucible-runner-adapter-test"));
    }

    #[test]
    fn huge_timeout_is_refused_without_overflow() {
        let _guard = ENV_LOCK.lock().unwrap();
        clean_environment();
        let root = temp_root("huge-timeout");
        make_executable(&root, "runner.sh", "printf spawned > marker.txt");
        let mut request = request(&root, "runner.sh");
        request.limits.timeout_ms = u64::MAX;
        let result = execute_request(&root, None, &request).unwrap();
        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "timeout_limit_unenforceable");
        assert!(!root.join("workspace/marker.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_chmod_or_follow_symlink_targets() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = temp_root("cleanup-symlink-target");
        let artifacts = root.join("workspace/.crucible");
        std::fs::create_dir_all(&artifacts).unwrap();
        let target = root.join("outside-target");
        std::fs::write(&target, b"keep-target").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&target, artifacts.join("target-link")).unwrap();

        cleanup_invocation_artifacts(&artifacts);

        assert!(!artifacts.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-target");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
}
