use super::*;
pub(super) fn execute_request(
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
            None,
        ));
    }
    if request.authority.network == NetworkAuthority::Allowlist {
        return Ok(refusal_result(
            request,
            "network_allowlist_refused",
            "network allowlists require a brokered host policy; the local sandbox cannot enforce host names",
            json!({"allowed_hosts": request.authority.allowed_hosts}),
            None,
        ));
    }
    if request.authority.network == NetworkAuthority::Anonymous {
        return Ok(refusal_result(
            request,
            "anonymous_network_refused",
            "the local single-process driver supports only denied network authority",
            json!({}),
            None,
        ));
    }
    if !sandbox_available() {
        return Ok(refusal_result(
            request,
            "sandbox_unavailable",
            "the local driver requires the macOS sandbox-exec backend",
            json!({}),
            None,
        ));
    }
    if !request.authority.credential_refs.is_empty() {
        return Ok(refusal_result(
            request,
            "credential_authority_refused",
            "credential references require a broker; the local driver never resolves credentials",
            json!({"credential_refs": request.authority.credential_refs}),
            None,
        ));
    }
    if request.limits.timeout_ms > MAX_TIMEOUT_MS {
        return Ok(refusal_result(
            request,
            "timeout_limit_unenforceable",
            format!("timeout_ms exceeds the local driver limit of {MAX_TIMEOUT_MS}"),
            json!({"timeout_ms": request.limits.timeout_ms}),
            None,
        ));
    }
    if request.limits.max_output_bytes > MAX_CAPTURE_BYTES {
        return Ok(refusal_result(
            request,
            "output_limit_unenforceable",
            format!("max_output_bytes exceeds the driver cap of {MAX_CAPTURE_BYTES}"),
            json!({"max_output_bytes": request.limits.max_output_bytes}),
            None,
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
                None,
            ))
        }
    };
    if !workspace.is_dir() {
        return Ok(refusal_result(
            request,
            "workspace_missing",
            "declared workspace must exist and be a directory",
            json!({"workspace": request.input.workspace}),
            None,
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
                None,
            ))
        }
    };
    if authority_roots.len() != 1 || authority_roots[0] != workspace {
        return Ok(refusal_result(
            request,
            "filesystem_authority_refused",
            "the local driver requires exactly the declared workspace as its filesystem authority",
            json!({"workspace": workspace, "filesystem_roots": request.authority.filesystem_roots}),
            None,
        ));
    }
    if let Err(error) = workspace_size(&workspace) {
        return Ok(refusal_result(
            request,
            "filesystem_authority_refused",
            format!("workspace contains an unsafe filesystem entry: {error}"),
            json!({}),
            None,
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
                None,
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
            None,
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
                None,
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
                    None,
                ));
            }
        };
    if !executable.starts_with(&workspace) {
        return Ok(refusal_result(
            request,
            "executable_authority_escape",
            "configured executable is outside the declared workspace",
            json!({"executable": executable}),
            None,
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
            None,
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
                None,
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

pub(super) fn parse_args(value: &Value) -> Result<Vec<String>> {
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

pub(super) fn reject_unsafe_argument(value: &str) -> Result<()> {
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

pub(super) fn resolve_existing_declared_path(root: &Path, raw: &str) -> Result<PathBuf> {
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

pub(super) fn resolve_existing_path_no_symlink(path: &Path, root: &Path) -> Result<PathBuf> {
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
