use super::*;

#[cfg(test)]
pub(super) fn run_harbor_task(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<EvalReport> {
    run_harbor_task_with_selection(spec, runner, spec_path, out, &[])
}

fn harbor_aggregate_score(results: &[HarborTaskResult]) -> (Score, u64, u64, u64) {
    let scored = results
        .iter()
        .filter(|result| result.passed.is_some())
        .count() as u64;
    let passed = results
        .iter()
        .filter(|result| result.passed == Some(true))
        .count() as u64;
    let reliability_failures = results
        .iter()
        .filter(|result| result.reliability_failure.is_some())
        .count() as u64;
    let mut score = wilson_score("harbor_reward_pass_rate", passed, scored);
    if reliability_failures > 0 {
        score.point = None;
    }
    (score, scored, passed, reliability_failures)
}
pub(super) fn run_harbor_task_with_selection(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    requested_task_ids: &[String],
) -> anyhow::Result<EvalReport> {
    preflight_spec(spec, RunnerKind::HarborTask)?;

    let CorpusSpec::HarborTasks { config, tasks } = &runner.corpus else {
        anyhow::bail!("harbor_task runner requires corpus.source=harbor_tasks");
    };
    let selected_tasks = select_harbor_tasks(tasks, requested_task_ids)?;
    require_harbor_mount_under_home("job output directory", out)?;
    let prepared_tasks = selected_tasks
        .iter()
        .map(|task| {
            let task_dir = resolve_spec_path(spec_path, &task.task_dir);
            if !task_dir.exists() {
                anyhow::bail!(
                    "harbor task {:?} declares task_dir {} which does not exist",
                    task.task_id,
                    task_dir.display()
                );
            }
            require_harbor_mount_under_home("task_dir", &task_dir)?;
            Ok((*task, task_dir))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    validate_harbor_agent_selection(config)?;
    let identity = harbor_identity(config)?;
    let spec_dir = config
        .agent_import_path
        .as_ref()
        .map(|_| resolve_harbor_spec_dir(spec_path))
        .transpose()?;
    let harbor_version = check_harbor_available()?;
    let jobs_root = out.join("harbor-jobs");
    let mut task_results = Vec::with_capacity(selected_tasks.len());
    for (task, task_dir) in prepared_tasks {
        task_results.push(run_one_harbor_task(
            config,
            task,
            &task_dir,
            &jobs_root,
            spec_dir.as_deref(),
        )?);
    }

    let (score, scored, passed, reliability_failures) = harbor_aggregate_score(&task_results);
    let evidence_path = out.join("harbor-run.json");
    write_json(
        &evidence_path,
        &HarborRunEvidence {
            schema_version: "crucible.harbor_run_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: runner.kind,
            agent: config.agent.clone(),
            agent_import_path: config.agent_import_path.clone(),
            model: config.model.clone(),
            harbor_version: &harbor_version,
            composition: identity.composition.as_deref(),
            reasoning_effort: identity.reasoning_effort.as_deref(),
            network_authority: &identity.network_authority,
            agent_kwargs_digest: &identity.agent_kwargs_digest,
            agent_allowed_hosts_digest: &identity.agent_allowed_hosts_digest,
            resource_envelope: config.resource_envelope,
            score: &score,
            totals: PromptTotals {
                tasks: scored,
                passed,
                failed: scored - passed,
            },
            reliability_failures,
            tasks: &task_results,
        },
    )?;

    let aggregate_note = if reliability_failures > 0 {
        format!(
            "Ran {} Harbor task(s) under agent {:?}: {} verifier-scored and {} reliability failures; aggregate capability is unresolved.",
            selected_tasks.len(), config.agent, scored, reliability_failures
        )
    } else {
        format!(
            "Ran {} Harbor task(s) under agent {:?}: {} verifier-scored and no reliability failures.",
            selected_tasks.len(), config.agent, scored
        )
    };
    Ok(EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Harbor task benchmark"),
        score,
        pass_at_k: None,
        artifacts: vec![spec_path.display().to_string(), evidence_path.display().to_string()],
        notes: vec![
            "Executed from a Crucible-authored harbor_task runner, shelling out to the `harbor` CLI per task (backlog/Powder crucible-034).".to_string(),
            aggregate_note,
        ],
    })
}

/// Refuse before spawning any subprocess when `harbor` or Docker aren't on
/// this machine, with an actionable message instead of a raw spawn failure or
/// a confusing mid-run Docker error.
const REQUIRED_HARBOR_VERSION: &str = "0.13.1";
pub(super) const HARBOR_SAFE_ENV_KEYS: &[&str] = &[
    "PATH",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "HOME",
];

fn apply_harbor_environment(command: &mut Command) {
    command.env_clear();
    for key in HARBOR_SAFE_ENV_KEYS {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

pub(super) fn check_harbor_available() -> anyhow::Result<String> {
    let mut harbor_command = Command::new("harbor");
    apply_harbor_environment(&mut harbor_command);
    let harbor = harbor_command
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .context("probing Harbor version")?;
    let harbor_version = String::from_utf8_lossy(&harbor.stdout);
    let harbor_version = format!(
        "{}{}",
        harbor_version,
        String::from_utf8_lossy(&harbor.stderr)
    );
    if !harbor.status.success() {
        anyhow::bail!(
            "harbor_task runner requires Harbor {REQUIRED_HARBOR_VERSION}; `harbor --version` failed: {}",
            harbor_version.trim()
        );
    }
    if harbor_version.split_whitespace().last() != Some(REQUIRED_HARBOR_VERSION) {
        anyhow::bail!(
            "harbor_task runner requires Harbor {REQUIRED_HARBOR_VERSION}; observed {:?}",
            harbor_version.trim()
        );
    }
    let mut docker_command = Command::new("docker");
    apply_harbor_environment(&mut docker_command);
    let docker_ok = docker_command
        .arg("info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !docker_ok {
        anyhow::bail!(
            "harbor_task runner requires a running Docker daemon (e.g. Colima); `docker info` did not succeed"
        );
    }
    Ok(harbor_version.trim().to_string())
}

/// Refuse a Harbor bind-mount source outside `$HOME`: Colima's default
/// configuration only exposes `$HOME` to its Docker VM. A task or job-output
/// directory elsewhere resolves as empty inside the container and Harbor can
/// persist an ordinary-looking zero-score `RewardFileNotFoundError` run — a
/// measurement failure far from its real cause. Caught before any subprocess
/// spawns.
pub(super) fn require_harbor_mount_under_home(kind: &str, resolved: &Path) -> anyhow::Result<()> {
    let home = std::env::var("HOME").context(
        "harbor_task runner requires $HOME to be set (Colima mounts $HOME, not arbitrary paths)",
    )?;
    let home = canonicalize_existing(Path::new(&home));
    let resolved = std::path::absolute(resolved)
        .with_context(|| format!("resolving Harbor {kind} {}", resolved.display()))?;
    let resolved = canonicalize_existing(&resolved);
    if !resolved.starts_with(&home) {
        anyhow::bail!(
            "harbor {kind} {} resolves outside $HOME ({}); Colima only bind-mounts $HOME into its Docker VM, so this path can fail inside the container with RewardFileNotFoundError — choose a path under $HOME",
            resolved.display(),
            home.display()
        );
    }
    Ok(())
}

/// Job name every harbor trial runs under. A single fixed name, not a
/// per-invocation unique id: [`prepare_harbor_job_dir`] clears this slot
/// before every run, so reuse is intentional (the isolation guarantee is "no
/// artifact survives across a reused slot", not "every slot is unique").
const HARBOR_JOB_NAME: &str = "run";

/// The job output directory a harbor task's trial writes to:
/// `jobs_root/<task_id>/<HARBOR_JOB_NAME>`. The task id is validated before
/// path construction so the result remains under `jobs_root`.
pub(super) fn harbor_job_dir(
    jobs_root: &Path,
    task_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    validate_harbor_task_id(task_id)?;
    Ok(jobs_root.join(task_id).join(HARBOR_JOB_NAME))
}

/// Prepare a harbor trial's job output directory: create `jobs_root/task_id`
/// and clear any stale `HARBOR_JOB_NAME` slot left by a prior run of the same
/// task id, so a new trial never inherits artifacts a previous trial wrote
/// there. This is the isolation contract's "no access to
/// sibling-trial or prior-run artifacts" and "fresh working directory"
/// guarantees, mechanically enforced (docs/AGENTS.md "Trial isolation") —
/// exercised directly by this module's `harbor_job_directory_clears_prior_trial_artifacts_before_reuse`
/// and `harbor_job_directories_are_disjoint_across_task_ids` tests, without
/// needing a live `harbor`/Docker install.
pub(super) fn prepare_harbor_job_dir(
    jobs_root: &Path,
    task_id: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let job_dir = harbor_job_dir(jobs_root, task_id)?;
    let jobs_dir = job_dir
        .parent()
        .context("Harbor job path has no task directory parent")?;
    std::fs::create_dir_all(jobs_dir)
        .with_context(|| format!("creating harbor jobs directory {}", jobs_dir.display()))?;
    if job_dir.exists() {
        std::fs::remove_dir_all(&job_dir).with_context(|| {
            format!("clearing stale harbor job directory {}", job_dir.display())
        })?;
    }
    Ok(job_dir)
}

pub(super) fn validate_harbor_agent_selection(config: &HarborRunConfig) -> anyhow::Result<()> {
    if config
        .agent_import_path
        .as_deref()
        .is_some_and(|path| path.trim().is_empty())
    {
        anyhow::bail!("harbor agent_import_path must not be blank");
    }
    validate_harbor_agent_kwargs(&config.agent_kwargs)?;
    validate_harbor_allowed_hosts(&config.agent_allowed_hosts)?;
    Ok(())
}

pub(super) fn validate_harbor_agent_kwargs(
    kwargs: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    // Harbor owns the kwarg namespace; Crucible validates only command-safe syntax.
    for (key, value) in kwargs {
        if key.is_empty()
            || key.starts_with('-')
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            anyhow::bail!("malformed Harbor agent kwarg key {:?}", key);
        }
        if value.is_empty()
            || value.contains('=')
            || value
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            anyhow::bail!("malformed Harbor agent kwarg value for key {:?}", key);
        }
    }
    Ok(())
}

fn validate_harbor_allowed_hosts(hosts: &[String]) -> anyhow::Result<()> {
    if hosts.windows(2).any(|pair| pair[0] >= pair[1]) {
        anyhow::bail!("Harbor agent allowed hosts must be sorted and unique");
    }
    for host in hosts {
        if host.is_empty()
            || host.len() > 253
            || host.eq_ignore_ascii_case("localhost")
            || host.parse::<std::net::IpAddr>().is_ok()
            || host.contains("://")
            || host.chars().any(|character| {
                character.is_whitespace()
                    || character.is_control()
                    || matches!(character, '/' | '?' | '#' | '@' | ':' | '*' | '[' | ']')
            })
        {
            anyhow::bail!("malformed Harbor agent allowed host {:?}", host);
        }
        for label in host.split('.') {
            if label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                anyhow::bail!("malformed Harbor agent allowed host {:?}", host);
            }
        }
    }
    Ok(())
}

fn resolve_harbor_spec_dir(spec_path: &Path) -> anyhow::Result<PathBuf> {
    let parent = spec_path.parent().unwrap_or_else(|| Path::new("."));
    let absolute = std::path::absolute(parent)
        .with_context(|| format!("resolving Harbor spec directory {}", parent.display()))?;
    std::fs::canonicalize(&absolute).with_context(|| {
        format!(
            "canonicalizing Harbor spec directory {}",
            absolute.display()
        )
    })
}

pub(super) fn harbor_pythonpath(spec_dir: &Path) -> anyhow::Result<std::ffi::OsString> {
    let mut paths = vec![spec_dir.to_path_buf()];
    // Also include the repo root (parent of the EvalSpec directory) so that
    // repo-level Python modules (e.g., crucible.harbor_agents) are importable
    // when `agent_import_path` targets a module inside the repo.
    if let Some(repo_root) = spec_dir.parent() {
        paths.push(repo_root.to_path_buf());
    }
    std::env::join_paths(paths).context("constructing Harbor child PYTHONPATH")
}

pub(super) fn build_harbor_command(
    config: &HarborRunConfig,
    task_dir: &Path,
    jobs_dir: &Path,
    spec_dir: Option<&Path>,
) -> anyhow::Result<Command> {
    validate_harbor_agent_selection(config)?;

    let mut command = Command::new("harbor");
    apply_harbor_environment(&mut command);
    command.arg("run").arg("-p").arg(task_dir);
    match &config.agent_import_path {
        Some(import_path) => {
            let spec_dir = spec_dir
                .context("custom Harbor agent imports require the EvalSpec parent directory")?;
            command.arg("--agent-import-path").arg(import_path);
            command.env("PYTHONPATH", harbor_pythonpath(spec_dir)?);
        }
        None => {
            command.arg("-a").arg(&config.agent);
        }
    }
    command
        .arg("-o")
        .arg(jobs_dir)
        .arg("--job-name")
        .arg(HARBOR_JOB_NAME)
        // Auto-confirm host-environment-access prompts: this subprocess has
        // no interactive stdin, so an unconfirmed prompt would otherwise hang
        // until the timeout below kills it rather than failing fast.
        .arg("-y")
        .arg("-k")
        .arg("1")
        .arg("-n")
        .arg("1")
        .arg("--max-retries")
        .arg("0");
    if let Some(model) = &config.model {
        command.arg("-m").arg(model);
    }
    for (key, value) in &config.agent_kwargs {
        command.arg("--agent-kwarg").arg(format!("{key}={value}"));
    }
    for host in &config.agent_allowed_hosts {
        command.arg("--allow-agent-host").arg(host);
    }
    Ok(command)
}

fn harbor_reliability_result(
    config: &HarborRunConfig,
    task: &HarborTaskSpec,
    task_dir: &Path,
    jobs_root: &Path,
    code: &str,
    message: impl Into<String>,
    latency_ms: u64,
) -> anyhow::Result<HarborTaskResult> {
    let policy = harbor_reliability_policy(code)
        .or_else(|| harbor_reliability_policy("harbor_execution_failed"))
        .expect("Harbor default reliability policy must be supported");
    let code = policy.code;
    let retryable = policy.retryable;
    let run_dir = harbor_job_dir(jobs_root, &task.task_id)?;
    let trial_dir = run_dir.join("_census-reliability");
    std::fs::create_dir_all(&trial_dir)
        .with_context(|| format!("creating reliability evidence for task {:?}", task.task_id))?;
    let message = message.into();
    let result_json = serde_json::json!({
        "schema_version": HARBOR_TRIAL_RECEIPT_SCHEMA,
        "task_name": task.task_id,
        "exception_info": {
            "exception_type": "HarborReliabilityFailure",
            "exception_message": message,
            "reliability_code": code,
        },
    });
    write_json(&trial_dir.join("result.json"), &result_json)?;
    let log_path = run_dir.join("harbor-run.log");
    if !log_path.exists() {
        std::fs::write(&log_path, format!("reliability_code={code}\n{message}\n"))
            .with_context(|| format!("writing Harbor reliability log {}", log_path.display()))?;
    }
    Ok(HarborTaskResult {
        task_id: task.task_id.clone(),
        task_dir: task_dir.display().to_string(),
        agent: config.agent.clone(),
        harbor_task_ref: task.task_dir.clone(),
        passed: None,
        reward: None,
        reward_breakdown: serde_json::Value::Null,
        reliability_failure: Some(
            serde_json::json!({"code": code, "retryable": retryable, "detail": {"message": message, "log": log_path.display().to_string()}}),
        ),
        latency_ms,
        verifier_summary: None,
        artifacts: vec![
            log_path.display().to_string(),
            trial_dir.join("result.json").display().to_string(),
        ],
        evidence_json: result_json,
    })
}

fn run_one_harbor_task(
    config: &HarborRunConfig,
    task: &HarborTaskSpec,
    task_dir: &Path,
    jobs_root: &Path,
    spec_dir: Option<&Path>,
) -> anyhow::Result<HarborTaskResult> {
    let jobs_dir_path = harbor_job_dir(jobs_root, &task.task_id)?;
    let jobs_dir = jobs_dir_path
        .parent()
        .context("Harbor job path has no task directory parent")?;
    let mut command = match build_harbor_command(config, task_dir, jobs_dir, spec_dir) {
        Ok(command) => command,
        Err(error) => {
            return harbor_reliability_result(
                config,
                task,
                task_dir,
                jobs_root,
                "harbor_command_invalid",
                error.to_string(),
                0,
            )
        }
    };
    let job_dir = match prepare_harbor_job_dir(jobs_root, &task.task_id) {
        Ok(path) => path,
        Err(error) => {
            return harbor_reliability_result(
                config,
                task,
                task_dir,
                jobs_root,
                "harbor_job_setup_failed",
                error.to_string(),
                0,
            )
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let started = Instant::now();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return harbor_reliability_result(
                config,
                task,
                task_dir,
                jobs_root,
                "harbor_spawn_failed",
                format!("spawning `harbor run` failed: {error}"),
                0,
            )
        }
    };
    let timeout_ms = config
        .job_timeout_ms
        .unwrap_or(HARBOR_DEFAULT_JOB_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_status)) => break false,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break true;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return harbor_reliability_result(
                    config,
                    task,
                    task_dir,
                    jobs_root,
                    "harbor_status_failed",
                    format!("checking Harbor subprocess status failed: {error}"),
                    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                );
            }
        }
    };
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => {
            return harbor_reliability_result(
                config,
                task,
                task_dir,
                jobs_root,
                "harbor_output_failed",
                format!("collecting Harbor subprocess output failed: {error}"),
                started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            )
        }
    };
    let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let log_path = jobs_dir.join("harbor-run.log");
    std::fs::write(
        &log_path,
        format!(
            "exit_status={:?}\ntimed_out={timed_out}\n--- stdout ---\n{}\n--- stderr ---\n{}\n",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
    .with_context(|| format!("writing harbor run log {}", log_path.display()))?;
    if timed_out {
        return harbor_reliability_result(
            config,
            task,
            task_dir,
            jobs_root,
            "adapter_timeout",
            format!(
                "Harbor run exceeded {timeout_ms}ms and was killed; see {}",
                log_path.display()
            ),
            latency_ms,
        );
    }
    if !output.status.success() {
        return harbor_reliability_result(
            config,
            task,
            task_dir,
            jobs_root,
            "harbor_process_failed",
            format!("Harbor exited unsuccessfully; see {}", log_path.display()),
            latency_ms,
        );
    }
    let trial_result = match read_harbor_trial_result(&job_dir) {
        Ok(value) => value,
        Err(error) => {
            return harbor_reliability_result(
                config,
                task,
                task_dir,
                jobs_root,
                "harbor_trial_missing",
                error.to_string(),
                latency_ms,
            )
        }
    };
    let trial_dir = trial_result.trial_dir;
    if let Err(error) = ensure_harbor_trial_evidence_readable(&trial_dir) {
        return harbor_reliability_result(
            config,
            task,
            task_dir,
            jobs_root,
            "harbor_trial_evidence_unreadable",
            error.to_string(),
            latency_ms,
        );
    }
    let result_json = trial_result.result_json;
    let (passed, reward, reward_breakdown, reliability_failure) = match harbor_outcome(&result_json)
    {
        HarborOutcome::Quality(reward) => (
            Some(reward.value >= 1.0),
            Some(reward.value),
            reward.breakdown,
            None,
        ),
        HarborOutcome::Reliability(failure) => (
            None,
            None,
            serde_json::Value::Null,
            Some(
                serde_json::json!({"code": failure.code, "retryable": failure.retryable, "detail": failure.detail}),
            ),
        ),
    };
    let harbor_task_ref = result_json
        .get("task_name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&task.task_dir)
        .to_string();
    let verifier_summary =
        std::fs::read_to_string(trial_dir.join("verifier").join("test-stdout.txt"))
            .ok()
            .map(|text| truncate_for_summary(&text, 2000));
    let mut artifacts = Vec::new();
    for candidate in ["verifier/reward.txt", "verifier/test-stdout.txt"] {
        let path = trial_dir.join(candidate);
        if path.exists() {
            artifacts.push(path.display().to_string());
        }
    }
    let artifacts_manifest = trial_dir.join("artifacts").join("manifest.json");
    if artifacts_manifest.exists() {
        artifacts.push(artifacts_manifest.display().to_string());
    }
    Ok(HarborTaskResult {
        task_id: task.task_id.clone(),
        task_dir: task_dir.display().to_string(),
        agent: config.agent.clone(),
        harbor_task_ref,
        passed,
        reward,
        reward_breakdown,
        reliability_failure,
        latency_ms,
        verifier_summary,
        artifacts,
        evidence_json: result_json,
    })
}

pub(super) fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!("{truncated}\n...[truncated]")
}

#[derive(Debug)]
pub(super) struct HarborTrialResult {
    pub(super) trial_dir: PathBuf,
    pub(super) result_json: serde_json::Value,
}

/// Locate and read the single trial's `result.json` under a Harbor job.
/// Missing or duplicated trial directories remain typed execution failures in
/// `run_one_harbor_task`; malformed JSON keeps its directory and becomes a
/// reliability-shaped result so later ingest can persist the attempt.
pub(super) fn read_harbor_trial_result(job_dir: &Path) -> anyhow::Result<HarborTrialResult> {
    let mut trial_dirs = Vec::new();
    for entry in std::fs::read_dir(job_dir)
        .with_context(|| format!("reading harbor job directory {}", job_dir.display()))?
    {
        let entry = entry.context("reading harbor job directory entry")?;
        if entry
            .file_type()
            .context("reading entry file type")?
            .is_dir()
        {
            trial_dirs.push(entry.path());
        }
    }
    match trial_dirs.len() {
        0 => anyhow::bail!("no trial subdirectory found under {}", job_dir.display()),
        1 => {}
        n => anyhow::bail!(
            "expected exactly one trial subdirectory under {} (single task, single attempt), found {n}",
            job_dir.display()
        ),
    }
    let trial_dir = trial_dirs.remove(0);
    let result_path = trial_dir.join("result.json");
    let bytes = std::fs::read(&result_path).with_context(|| {
        format!(
            "trial_evidence_unreadable: reading harbor trial result {}",
            result_path.display()
        )
    })?;
    let result_json: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            serde_json::json!({"schema_version": HARBOR_TRIAL_RECEIPT_SCHEMA, "exception_info": {"exception_type": "HarborTrialMalformed", "exception_message": error.to_string(), "reliability_code": "harbor_trial_malformed"}})
        }
    };
    Ok(HarborTrialResult {
        trial_dir,
        result_json,
    })
}

fn ensure_harbor_trial_evidence_readable(trial_dir: &Path) -> anyhow::Result<()> {
    for relative in [
        "verifier/reward.json",
        "verifier/reward.txt",
        "verifier/test-stdout.txt",
        "artifacts/manifest.json",
    ] {
        let path = trial_dir.join(relative);
        if path.exists() {
            std::fs::read(&path).with_context(|| {
                format!("trial_evidence_unreadable: reading {}", path.display())
            })?;
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct HarborRunEvidence<'a> {
    schema_version: &'static str,
    spec_id: String,
    spec: String,
    runner: RunnerKind,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_import_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    /// Exact version output observed during the preflight probe.
    harbor_version: &'a str,
    /// Agent composition and reasoning request as forwarded by agent kwargs.
    composition: Option<&'a str>,
    reasoning_effort: Option<&'a str>,
    /// Network authority is the agent host policy this runner supplied.
    network_authority: &'a str,
    agent_kwargs_digest: &'a str,
    agent_allowed_hosts_digest: &'a str,
    /// The sandbox's declared [`crucible_core::ResourceEnvelope`] (backlog
    /// 974), when the corpus author configured one.
    #[serde(skip_serializing_if = "Option::is_none")]
    resource_envelope: Option<ResourceEnvelope>,
    score: &'a Score,
    totals: PromptTotals,
    reliability_failures: u64,
    tasks: &'a [HarborTaskResult],
}

#[derive(Debug, Serialize)]
struct HarborTaskResult {
    task_id: String,
    task_dir: String,
    agent: String,
    harbor_task_ref: String,
    passed: Option<bool>,
    reward: Option<f64>,
    reward_breakdown: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    reliability_failure: Option<serde_json::Value>,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    verifier_summary: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artifacts: Vec<String>,
    evidence_json: serde_json::Value,
}
#[cfg(test)]
mod tests {
    use super::*;

    fn task(passed: Option<bool>, reliability: bool) -> HarborTaskResult {
        HarborTaskResult {
            task_id: "task".to_string(),
            task_dir: "task".to_string(),
            agent: "agent".to_string(),
            harbor_task_ref: "task".to_string(),
            passed,
            reward: passed.map(|value| if value { 1.0 } else { 0.0 }),
            reward_breakdown: serde_json::Value::Null,
            reliability_failure: reliability
                .then_some(serde_json::json!({"code": "provider_policy_refused"})),
            latency_ms: 0,
            verifier_summary: None,
            artifacts: Vec::new(),
            evidence_json: serde_json::Value::Null,
        }
    }

    #[test]
    fn mixed_quality_and_reliability_has_no_capability_point() {
        let (score, scored, passed, reliability_failures) = harbor_aggregate_score(&[
            task(Some(true), false),
            task(Some(true), false),
            task(None, true),
        ]);
        assert_eq!((scored, passed, reliability_failures), (2, 2, 1));
        assert!(score.point.is_none());
    }
}
