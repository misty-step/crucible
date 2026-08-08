use super::*;
pub(super) fn snapshot_result_evidence(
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

pub(super) fn validate_result_files(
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

pub(super) fn finish_file_validation(errors: Vec<String>) -> Result<()> {
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

pub(super) fn sha256_file(path: &Path) -> Result<String> {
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

pub(super) fn input_snapshot_digest(workspace: &Path) -> Result<String> {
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

pub(super) fn workspace_size(path: &Path) -> Result<u64> {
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

pub(super) fn verify_declared_digest(declared: &str, actual_hex: &str) -> Result<()> {
    let expected = declared
        .strip_prefix("sha256:")
        .context("declared digest must use sha256 prefix")?;
    if expected != actual_hex {
        bail!("declared digest mismatch: expected sha256:{expected}, got sha256:{actual_hex}");
    }
    Ok(())
}

pub(super) fn refuse_ambient_credentials() -> Result<()> {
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

pub(super) fn requested_model(request: &RunnerExchangeRequest) -> Value {
    request.candidate.model.as_ref().map_or(
        Value::Null,
        |model| json!({"provider": model.provider, "name": model.name}),
    )
}

pub(super) struct FailureExecution {
    pub(super) started_at: Option<OffsetDateTime>,
    pub(super) finished_at: Option<OffsetDateTime>,
    pub(super) exit_code: Option<i32>,
}

pub(super) fn refusal_result(
    request: &RunnerExchangeRequest,
    code: &str,
    message: impl Into<String>,
    detail: Value,
    exit_code: Option<i32>,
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
        },
    )
}

pub(super) fn failure_result(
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
