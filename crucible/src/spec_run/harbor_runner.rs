use super::*;
static HARBOR_EXECUTION_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn harbor_execution_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let counter = HARBOR_EXECUTION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("harbor-exec-{millis}-{}-{counter}", std::process::id())
}

#[cfg(test)]
pub(super) fn run_harbor_task(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<EvalReport> {
    let db = std::env::temp_dir().join(format!(
        "crucible-harbor-test-ledger-{}",
        std::process::id()
    ));
    let options = RunOptions::default().with_ledger_db_path(&db);
    run_harbor_task_with_selection(spec, runner, spec_path, out, &options, &[])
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

struct RegisteredHarborTask {
    task: HarborTaskSpec,
    task_dir: PathBuf,
    started_at: String,
    registration: crate::run_store::ledger::AttemptRegistration,
}

struct PreparedHarborRun {
    identity: HarborIdentity,
    spec_dir: Option<PathBuf>,
    harbor_version: String,
}

struct HarborAttemptLifecycle {
    db_path: PathBuf,
    out: PathBuf,
    config: HarborRunConfig,
    jobs_root: PathBuf,
    attempts: Vec<RegisteredHarborTask>,
}

impl HarborAttemptLifecycle {
    fn new(db_path: PathBuf, out: PathBuf, config: HarborRunConfig, jobs_root: PathBuf) -> Self {
        Self {
            db_path,
            out,
            config,
            jobs_root,
            attempts: Vec::new(),
        }
    }

    fn register_all(
        &mut self,
        spec: &EvalSpec,
        spec_path: &Path,
        execution_id: &str,
        tasks: &[&HarborTaskSpec],
    ) -> anyhow::Result<()> {
        for task in tasks {
            let registration =
                harbor_registration(spec, spec_path, execution_id, &self.config, task)?;
            let started_at = now_rfc3339();
            crate::run_store::ledger::register_attempt(&self.db_path, &registration)?;
            self.attempts.push(RegisteredHarborTask {
                task: (**task).clone(),
                task_dir: resolve_spec_path(spec_path, &task.task_dir),
                started_at,
                registration,
            });
        }
        Ok(())
    }

    fn prepare(&self, spec: &EvalSpec, spec_path: &Path) -> anyhow::Result<PreparedHarborRun> {
        preflight_spec(spec, RunnerKind::HarborTask)?;
        for attempt in &self.attempts {
            if !attempt.task_dir.exists() {
                anyhow::bail!(
                    "harbor task {:?} declares task_dir {} which does not exist",
                    attempt.task.task_id,
                    attempt.task_dir.display()
                );
            }
            require_harbor_mount_under_home("task_dir", &attempt.task_dir)?;
        }
        validate_harbor_agent_selection(&self.config)?;
        let identity = harbor_identity(&self.config)?;
        let spec_dir = self
            .config
            .agent_import_path
            .as_ref()
            .map(|_| resolve_harbor_spec_dir(spec_path))
            .transpose()?;
        let harbor_version = check_harbor_available()?;
        Ok(PreparedHarborRun {
            identity,
            spec_dir,
            harbor_version,
        })
    }

    fn with_execution<T>(
        &self,
        attempt_index: usize,
        operation: impl FnOnce(&RegisteredHarborTask) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let attempt = self
            .attempts
            .get(attempt_index)
            .context("Harbor attempt index is out of bounds")?;
        with_attempt_execution_lease(&self.db_path, &attempt.registration, || operation(attempt))
    }

    fn run_one(
        &self,
        attempt_index: usize,
        prepared: &PreparedHarborRun,
    ) -> anyhow::Result<HarborTaskResult> {
        self.with_execution(attempt_index, |attempt| {
            run_one_harbor_task(
                &self.config,
                &attempt.task,
                &attempt.task_dir,
                &self.jobs_root,
                prepared.spec_dir.as_deref(),
            )
        })
    }

    fn finalize_result(
        &self,
        attempt: &RegisteredHarborTask,
        result: &HarborTaskResult,
        harbor_version: Option<&str>,
    ) -> anyhow::Result<()> {
        let outcome = harbor_terminal_outcome(
            &self.config,
            result,
            harbor_version,
            &self.out,
            &attempt.started_at,
        )
        .with_context(|| {
            format!(
                "building terminal outcome for Harbor task {}",
                attempt.registration.identity.attempt_id
            )
        })?;
        crate::run_store::ledger::finalize_attempt(
            &self.db_path,
            &attempt.registration,
            &outcome,
            &self.out,
        )
        .with_context(|| {
            format!(
                "finalizing Harbor task attempt {}",
                attempt.registration.identity.attempt_id
            )
        })?;
        Ok(())
    }

    fn finalize_one(
        &self,
        attempt_index: usize,
        result: &HarborTaskResult,
        harbor_version: Option<&str>,
    ) -> anyhow::Result<()> {
        let attempt = self
            .attempts
            .get(attempt_index)
            .context("Harbor attempt index is out of bounds")?;
        self.finalize_result(attempt, result, harbor_version)
    }

    fn finalize_remaining(
        &self,
        start: usize,
        failure_code: &str,
        message: &str,
    ) -> anyhow::Result<()> {
        let staging_error = std::fs::create_dir_all(&self.jobs_root).err();
        let mut first_error = None;
        for attempt in self.attempts.iter().skip(start) {
            let result = if let Some(error) = staging_error.as_ref() {
                let policy = harbor_reliability_policy(failure_code)
                    .or_else(|| harbor_reliability_policy("harbor_execution_failed"))
                    .expect("Harbor failure policy must be supported");
                let result = HarborTaskResult {
                    task_id: attempt.task.task_id.clone(),
                    task_dir: attempt.task_dir.display().to_string(),
                    agent: self.config.agent.clone(),
                    harbor_task_ref: attempt.task.task_dir.clone(),
                    passed: None,
                    reward: None,
                    reward_breakdown: serde_json::Value::Null,
                    reliability_failure: Some(serde_json::json!({
                        "code": policy.code,
                        "retryable": policy.retryable,
                        "detail": {"message": message},
                    })),
                    latency_ms: 0,
                    verifier_summary: None,
                    artifacts: Vec::new(),
                    evidence_json: serde_json::json!({
                        "schema_version": HARBOR_TRIAL_RECEIPT_SCHEMA,
                        "task_name": attempt.task.task_id,
                        "exception_info": {
                            "exception_type": "HarborReliabilityFailure",
                            "exception_message": message,
                            "reliability_code": policy.code,
                        },
                    }),
                };
                let mut outcome = harbor_terminal_outcome(
                    &self.config,
                    &result,
                    None,
                    &self.out,
                    &attempt.started_at,
                )?;
                outcome
                    .missing_artifacts
                    .push(crate::run_store::ledger::MissingArtifact {
                        kind: "harbor_reliability_evidence".to_string(),
                        path: format!(
                            "harbor-jobs/{}/run/_census-reliability/result.json",
                            attempt.task.task_id
                        ),
                        reason: format!("could not write requested output root: {error}"),
                    });
                crate::run_store::ledger::finalize_attempt(
                    &self.db_path,
                    &attempt.registration,
                    &outcome,
                    &self.out,
                )
                .map(|_| ())
            } else {
                harbor_reliability_result(
                    &self.config,
                    &attempt.task,
                    &attempt.task_dir,
                    &self.jobs_root,
                    failure_code,
                    message,
                    0,
                )
                .and_then(|result| self.finalize_result(attempt, &result, None))
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn fail_with_cleanup<T>(
        &self,
        start: usize,
        failure_code: &str,
        error: anyhow::Error,
    ) -> anyhow::Result<T> {
        match self.finalize_remaining(start, failure_code, &error.to_string()) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!(
                "finalizing remaining Harbor attempts failed: {cleanup_error}"
            ))),
        }
    }
}

fn harbor_model_provider(model: Option<&str>) -> Option<String> {
    model.and_then(|value| {
        value
            .split_once('/')
            .map(|(provider, _)| provider.to_string())
    })
}

fn harbor_registration(
    spec: &EvalSpec,
    spec_path: &Path,
    execution_id: &str,
    config: &HarborRunConfig,
    task: &HarborTaskSpec,
) -> anyhow::Result<crate::run_store::ledger::AttemptRegistration> {
    use crate::run_store::ledger::{AttemptIdentity, NormalizedDefinition, RequestedTreatment};

    let (source_revision, source_repo) = crate::run_store::git_provenance(spec_path.to_str());

    let benchmark_id = spec_id(spec, spec_path);
    let definition = serde_json::to_value(spec)?;
    let requested = serde_json::json!({
        "runner_kind": "harbor_task",
        "agent": config.agent,
        "agent_import_path": config.agent_import_path,
        "model_name": config.model,
        "composition": config.agent_kwargs.get("composition"),
        "reasoning_effort": config.agent_kwargs.get("reasoning_effort").or_else(|| config.agent_kwargs.get("thinking")),
        "network_authority": if config.agent_allowed_hosts.is_empty() { "task_manifest" } else { "agent_allowlist" },
        "agent_allowed_hosts": config.agent_allowed_hosts,
        "resource_envelope": config.resource_envelope,
        "harbor_version": REQUIRED_HARBOR_VERSION,
        "job_timeout_ms": config.job_timeout_ms,
    });
    let attempt_id = format!("harbor:{execution_id}:{benchmark_id}:{}", task.task_id);
    Ok(crate::run_store::ledger::AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: attempt_id.clone(),
            idempotency_key: attempt_id,
            source: "native_harbor".to_string(),
            benchmark_id,
            task_id: Some(task.task_id.clone()),
        },
        definition: NormalizedDefinition {
            eval_id: spec_id(spec, spec_path),
            schema_version: Some(spec.schema_version.clone()),
            definition,
            source_repo,
            source_revision,
        },
        treatment: RequestedTreatment {
            model_provider: harbor_model_provider(config.model.as_deref()),
            model_name: config.model.clone(),
            reasoning_effort: config
                .agent_kwargs
                .get("reasoning_effort")
                .or_else(|| config.agent_kwargs.get("thinking"))
                .cloned(),
            harness_name: Some(config.agent.clone()),
            harness_version: Some(REQUIRED_HARBOR_VERSION.to_string()),
            composition: config.agent_kwargs.get("composition").cloned(),
            requested,
        },
        request_envelope: None,
    })
}

fn harbor_artifact_paths(
    out: &Path,
    result: &HarborTaskResult,
) -> anyhow::Result<Vec<crate::run_store::ledger::ArtifactPath>> {
    let root = std::fs::canonicalize(out)
        .with_context(|| format!("resolving Harbor run output root {}", out.display()))?;
    let mut seen = BTreeSet::new();
    result
        .artifacts
        .iter()
        .map(|raw| {
            let path = Path::new(raw);
            let resolved = std::fs::canonicalize(path).with_context(|| {
                format!("resolving declared Harbor artifact {}", path.display())
            })?;
            let relative = resolved.strip_prefix(&root).map_err(|_| {
                anyhow::anyhow!(
                    "declared Harbor artifact {} is outside run output root {}",
                    path.display(),
                    root.display()
                )
            })?;
            if relative.as_os_str().is_empty() {
                anyhow::bail!(
                    "declared Harbor artifact {} resolves to the run output root",
                    path.display()
                );
            }
            let metadata = std::fs::metadata(&resolved)
                .with_context(|| format!("reading declared Harbor artifact {}", path.display()))?;
            if !metadata.is_file() {
                anyhow::bail!(
                    "declared Harbor artifact {} is not a readable file",
                    path.display()
                );
            }
            std::fs::File::open(&resolved)
                .with_context(|| format!("opening declared Harbor artifact {}", path.display()))?;
            if !seen.insert(relative.to_path_buf()) {
                return Ok(None);
            }
            let media_type = match relative.extension().and_then(|ext| ext.to_str()) {
                Some("json") => "application/json",
                Some("txt" | "log") => "text/plain",
                _ => "application/octet-stream",
            };
            Ok(Some(crate::run_store::ledger::ArtifactPath {
                kind: "harbor_trial_evidence".to_string(),
                path: relative.to_path_buf(),
                expected_sha256: None,
                media_type: Some(media_type.to_string()),
                required: true,
            }))
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .map(|paths| paths.into_iter().flatten().collect())
}

fn harbor_terminal_outcome(
    config: &HarborRunConfig,
    result: &HarborTaskResult,
    harbor_version: Option<&str>,
    out: &Path,
    started_at: &str,
) -> anyhow::Result<crate::run_store::ledger::TerminalOutcome> {
    use crate::run_store::ledger::{ScoreFields, TerminalOutcome, UsageFields};

    let finished_at = now_rfc3339();
    let observed_harness_version = harbor_version.map(str::to_string);
    let mut outcome = TerminalOutcome {
        status: "completed".to_string(),
        outcome: if result.passed == Some(true) {
            "pass".to_string()
        } else {
            "fail".to_string()
        },
        quality_eligible: result.passed.is_some(),
        observed_model_provider: None,
        observed_model_name: None,
        observed_reasoning_effort: config
            .agent_kwargs
            .get("reasoning_effort")
            .or_else(|| config.agent_kwargs.get("thinking"))
            .cloned(),
        observed_harness_name: Some(config.agent.clone()),
        observed_harness_version,
        observed_composition: config.agent_kwargs.get("composition").cloned(),
        score: ScoreFields {
            metric: result.passed.map(|_| "harbor_reward".to_string()),
            successes: result.passed.map(u64::from),
            sample_size: result.passed.map(|_| 1),
            point: result.reward,
            ..ScoreFields::default()
        },
        usage: UsageFields {
            latency_ms: Some(result.latency_ms),
            ..UsageFields::default()
        },
        started_at: Some(started_at.to_string()),
        finished_at: Some(finished_at),
        artifacts: harbor_artifact_paths(out, result)?,
        ..TerminalOutcome::default()
    };
    if let Some(failure) = result.reliability_failure.as_ref() {
        let code = failure
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("harbor_execution_failed");
        let policy = harbor_reliability_policy(code)
            .or_else(|| harbor_reliability_policy("harbor_execution_failed"))
            .expect("Harbor default reliability policy must be supported");
        let retryable = failure
            .get("retryable")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(policy.retryable);
        outcome.status =
            if crucible_core::harbor_reliability_is_runtime(policy.class, policy.code, retryable) {
                "failed".to_string()
            } else {
                "invalid".to_string()
            };
        outcome.outcome = "unknown".to_string();
        outcome.quality_eligible = false;
        outcome.failure_class = Some(policy.class.to_string());
        outcome.failure_code = Some(policy.code.to_string());
        outcome.retryable = Some(retryable);
        outcome.score = ScoreFields::default();
    }
    Ok(outcome)
}

pub(super) fn run_harbor_task_with_selection(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    options: &RunOptions,
    requested_task_ids: &[String],
) -> anyhow::Result<EvalReport> {
    let CorpusSpec::HarborTasks { config, tasks } = &runner.corpus else {
        anyhow::bail!("harbor_task runner requires corpus.source=harbor_tasks");
    };
    let selected_tasks = select_harbor_tasks(tasks, requested_task_ids)?;
    let selected_count = selected_tasks.len();
    let db_path = options
        .ledger_db_path
        .clone()
        .unwrap_or_else(crate::run_store::default_db_path);
    let execution_id = harbor_execution_id();
    let jobs_root = out.join("harbor-jobs");
    require_harbor_mount_under_home("job output directory", out)?;

    let mut lifecycle =
        HarborAttemptLifecycle::new(db_path, out.to_path_buf(), config.clone(), jobs_root);
    let prepared = lifecycle
        .register_all(spec, spec_path, &execution_id, &selected_tasks)
        .and_then(|_| lifecycle.prepare(spec, spec_path));
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return lifecycle.fail_with_cleanup(0, "harbor_command_invalid", error);
        }
    };

    let mut task_results = Vec::with_capacity(lifecycle.attempts.len());
    for attempt_index in 0..lifecycle.attempts.len() {
        let result = match lifecycle.run_one(attempt_index, &prepared) {
            Ok(result) => result,
            Err(error) => {
                return lifecycle.fail_with_cleanup(
                    attempt_index,
                    "harbor_execution_failed",
                    error,
                );
            }
        };
        if let Err(error) =
            lifecycle.finalize_one(attempt_index, &result, Some(&prepared.harbor_version))
        {
            return lifecycle.fail_with_cleanup(attempt_index, "harbor_finalize_failed", error);
        }
        task_results.push(result);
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
            agent: lifecycle.config.agent.clone(),
            agent_import_path: lifecycle.config.agent_import_path.clone(),
            model: lifecycle.config.model.clone(),
            harbor_version: &prepared.harbor_version,
            composition: prepared.identity.composition.as_deref(),
            reasoning_effort: prepared.identity.reasoning_effort.as_deref(),
            network_authority: &prepared.identity.network_authority,
            agent_kwargs_digest: &prepared.identity.agent_kwargs_digest,
            agent_allowed_hosts_digest: &prepared.identity.agent_allowed_hosts_digest,
            resource_envelope: lifecycle.config.resource_envelope,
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
            selected_count, lifecycle.config.agent, scored, reliability_failures
        )
    } else {
        format!(
            "Ran {} Harbor task(s) under agent {:?}: {} verifier-scored and no reliability failures.",
            selected_count, lifecycle.config.agent, scored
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
    validate_sorted_unique_harbor_hosts(
        hosts,
        "Harbor agent allowed hosts must be sorted and unique",
    )?;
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
fn readable_harbor_files(root: &Path) -> Vec<String> {
    fn walk(path: &Path, files: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                walk(&path, files);
            } else if file_type.is_file() && std::fs::File::open(&path).is_ok() {
                files.push(path.display().to_string());
            }
        }
    }

    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort();
    files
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
    let failure_dir = run_dir.join(format!("_census-reliability-{}", harbor_execution_id()));
    std::fs::create_dir_all(&failure_dir)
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
    write_json(&failure_dir.join("result.json"), &result_json)?;
    let log_path = failure_dir.join("harbor-run.log");
    std::fs::write(&log_path, format!("reliability_code={code}\n{message}\n"))
        .with_context(|| format!("writing Harbor reliability log {}", log_path.display()))?;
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
        artifacts: readable_harbor_files(&failure_dir),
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
    if let Err(error) = std::fs::write(
        &log_path,
        format!(
            "exit_status={:?}\ntimed_out={timed_out}\n--- stdout ---\n{}\n--- stderr ---\n{}\n",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    ) {
        return harbor_reliability_result(
            config,
            task,
            task_dir,
            jobs_root,
            "harbor_output_failed",
            format!(
                "writing harbor run log {} failed: {error}",
                log_path.display()
            ),
            latency_ms,
        );
    }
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
    let artifacts = readable_harbor_files(jobs_dir);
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
            std::fs::File::open(&path).with_context(|| {
                format!("trial_evidence_unreadable: opening {}", path.display())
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
    fn harbor_config() -> HarborRunConfig {
        HarborRunConfig {
            agent: "agent".to_string(),
            agent_import_path: None,
            model: Some("provider/model".to_string()),
            job_timeout_ms: Some(1),
            resource_envelope: None,
            agent_kwargs: BTreeMap::new(),
            agent_allowed_hosts: Vec::new(),
        }
    }

    fn harbor_spec() -> EvalSpec {
        serde_json::from_value(serde_json::json!({
            "id": "harbor-test",
            "task": "harbor task"
        }))
        .expect("minimal Harbor spec")
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "crucible-harbor-ledger-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch directory");
        root
    }

    #[test]
    fn registration_is_committed_before_provider_launch() {
        let root = scratch("ordering");
        let db = root.join("ledger.sqlite");
        let spec = harbor_spec();
        let config = harbor_config();
        let task = HarborTaskSpec {
            task_id: "task".to_string(),
            task_dir: "task".to_string(),
        };
        let registration = harbor_registration(
            &spec,
            Path::new("spec.json"),
            "execution-order",
            &config,
            &task,
        )
        .expect("Harbor registration");
        assert_eq!(
            registration.definition.definition,
            serde_json::to_value(&spec).unwrap()
        );
        crate::run_store::ledger::register_attempt(&db, &registration)
            .expect("registration commit");

        let launch = || {
            let detail =
                crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id)
                    .expect("query before launch");
            assert_eq!(detail.attempt.status, "registered");
        };
        launch();
    }

    #[test]
    fn live_harbor_task_excludes_its_claim_while_queued_registration_reconciles() {
        let root = scratch("live-and-queued");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("output directory");
        let db = root.join("ledger.sqlite");
        let spec = harbor_spec();
        let tasks = [
            HarborTaskSpec {
                task_id: "active".to_string(),
                task_dir: "active".to_string(),
            },
            HarborTaskSpec {
                task_id: "queued".to_string(),
                task_dir: "queued".to_string(),
            },
        ];
        let selected = tasks.iter().collect::<Vec<_>>();
        let mut lifecycle = HarborAttemptLifecycle::new(
            db.clone(),
            out.clone(),
            harbor_config(),
            out.join("harbor-jobs"),
        );
        lifecycle
            .register_all(&spec, Path::new("spec.json"), "live-and-queued", &selected)
            .expect("pre-register Harbor tasks");
        let active_id = lifecycle.attempts[0]
            .registration
            .identity
            .attempt_id
            .clone();
        let queued_id = lifecycle.attempts[1]
            .registration
            .identity
            .attempt_id
            .clone();

        lifecycle
            .with_execution(0, |_| {
                let conn = rusqlite::Connection::open(&db).expect("open Harbor ledger");
                let executing: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM eval_attempt_events
                         WHERE attempt_id = ?1 AND status = 'executing'",
                        rusqlite::params![&active_id],
                        |row| row.get(0),
                    )
                    .expect("executing claim before task work");
                assert_eq!(executing, 1);
                conn.execute("UPDATE eval_attempts SET updated_at_unix_ms = 0", [])
                    .expect("simulate stale cutoff during live task");
                drop(conn);
                assert_eq!(
                    crate::run_store::ledger::reconcile_stale_attempts(&db, i64::MAX)
                        .expect("reconcile live cutoff"),
                    1
                );
                Ok(())
            })
            .expect("live Harbor task lease");

        let active =
            crate::run_store::ledger::show_attempt(&db, &active_id).expect("active Harbor attempt");
        let queued =
            crate::run_store::ledger::show_attempt(&db, &queued_id).expect("queued Harbor attempt");
        assert_eq!(active.attempt.status, "registered");
        assert_eq!(queued.attempt.status, "lost");
        assert_eq!(
            queued.attempt.failure_code.as_deref(),
            Some("stale_attempt")
        );
    }

    #[test]
    fn registration_captures_git_provenance_for_spec_path() {
        let spec_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("spec_run")
            .join("harbor_runner.rs");
        let registration = harbor_registration(
            &harbor_spec(),
            &spec_path,
            "provenance",
            &harbor_config(),
            &HarborTaskSpec {
                task_id: "task".to_string(),
                task_dir: "task".to_string(),
            },
        )
        .expect("Harbor registration");
        assert_eq!(
            registration.treatment.model_provider.as_deref(),
            Some("provider")
        );
        assert_eq!(
            registration.treatment.model_name.as_deref(),
            Some("provider/model")
        );
        let source_repo = registration
            .definition
            .source_repo
            .expect("git-backed spec repository");
        assert!(!source_repo.is_empty());
        let source_revision = registration
            .definition
            .source_revision
            .expect("git-backed spec revision");
        assert_eq!(source_revision.len(), 40);
        assert!(source_revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn harbor_declared_missing_artifact_is_rejected() {
        let root = scratch("missing-artifact");
        let mut result = task(Some(true), false);
        result.artifacts = vec![root.join("missing.txt").display().to_string()];

        let error =
            harbor_artifact_paths(&root, &result).expect_err("missing declared artifact must fail");
        assert!(error
            .to_string()
            .contains("resolving declared Harbor artifact"));
    }

    #[test]
    fn harbor_declared_escaping_artifact_is_rejected() {
        let root = scratch("escaping-artifact");
        let outside = root.with_file_name("crucible-harbor-ledger-escaping-artifact-file");
        std::fs::write(&outside, "outside").expect("outside artifact");
        let mut result = task(Some(true), false);
        result.artifacts = vec![outside.display().to_string()];

        let error = harbor_artifact_paths(&root, &result)
            .expect_err("escaping declared artifact must fail");
        assert!(error.to_string().contains("outside run output root"));
        let _ = std::fs::remove_file(outside);
    }

    #[test]
    fn preflight_failure_cleans_up_all_registered_attempts() {
        let root = scratch("preflight-cleanup");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("output directory");
        let db = root.join("ledger.sqlite");
        let spec = harbor_spec();
        let config = harbor_config();
        let tasks = [
            HarborTaskSpec {
                task_id: "first".to_string(),
                task_dir: "missing-first".to_string(),
            },
            HarborTaskSpec {
                task_id: "second".to_string(),
                task_dir: "missing-second".to_string(),
            },
        ];
        let selected = tasks.iter().collect::<Vec<_>>();
        let mut lifecycle =
            HarborAttemptLifecycle::new(db.clone(), out.clone(), config, out.join("harbor-jobs"));
        lifecycle
            .register_all(
                &spec,
                Path::new("spec.json"),
                "preflight-cleanup",
                &selected,
            )
            .expect("all Harbor attempts register");
        let preparation_error = lifecycle
            .prepare(&spec, Path::new("spec.json"))
            .err()
            .expect("preflight must fail for the minimal spec");
        lifecycle
            .fail_with_cleanup::<()>(0, "harbor_command_invalid", preparation_error)
            .expect_err("preflight failure must return the original error");

        for attempt in &lifecycle.attempts {
            let detail = crate::run_store::ledger::show_attempt(
                &db,
                &attempt.registration.identity.attempt_id,
            )
            .expect("cleaned-up attempt");
            assert_eq!(detail.attempt.status, "invalid");
            assert_eq!(detail.attempt.outcome, "unknown");
            assert_eq!(
                detail.attempt.failure_code.as_deref(),
                Some("harbor_command_invalid")
            );
            assert!(!detail.attempt.quality_eligible);
        }
    }

    #[test]
    fn spawn_failure_is_finalized_with_cas_evidence() {
        let root = scratch("spawn-failure");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("output directory");
        let db = root.join("ledger.sqlite");
        let spec = harbor_spec();
        let config = harbor_config();
        let task = HarborTaskSpec {
            task_id: "task".to_string(),
            task_dir: "task".to_string(),
        };
        let mut lifecycle = HarborAttemptLifecycle::new(
            db.clone(),
            out.clone(),
            config.clone(),
            out.join("harbor-jobs"),
        );
        lifecycle
            .register_all(&spec, Path::new("spec.json"), "execution-failure", &[&task])
            .expect("Harbor registration");
        let registration = lifecycle.attempts[0].registration.clone();
        let started_at = lifecycle.attempts[0].started_at.clone();
        std::thread::sleep(Duration::from_millis(1));
        let result = lifecycle
            .with_execution(0, |_| {
                harbor_reliability_result(
                    &config,
                    &task,
                    Path::new("task"),
                    &out.join("harbor-jobs"),
                    "harbor_spawn_failed",
                    "fake Harbor was unavailable",
                    0,
                )
            })
            .expect("claimed reliability result");
        lifecycle
            .finalize_one(0, &result, None)
            .expect("terminal commit");

        let detail = crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id)
            .expect("query finalized attempt");
        assert_eq!(detail.attempt.status, "failed");
        assert_eq!(detail.attempt.outcome, "unknown");
        assert_eq!(
            detail.attempt.failure_code.as_deref(),
            Some("harbor_spawn_failed")
        );
        assert_eq!(detail.attempt.model.as_deref(), Some("provider/model"));
        assert_eq!(detail.attempt.observed_model, None);
        assert_eq!(detail.observed_treatment.get("observed_model_name"), None);
        let requested = crate::run_store::ledger::list_attempts(
            &db,
            &crate::run_store::ledger::AttemptListFilter {
                model: Some("provider/model".to_string()),
                ..Default::default()
            },
        )
        .expect("query requested model");
        assert_eq!(requested.attempts.len(), 1);
        let observed = crate::run_store::ledger::list_attempts(
            &db,
            &crate::run_store::ledger::AttemptListFilter {
                observed_model: Some("provider/model".to_string()),
                ..Default::default()
            },
        )
        .expect("query observed model");
        assert!(observed.attempts.is_empty());
        assert_eq!(
            detail.attempt.started_at.as_deref(),
            Some(started_at.as_str())
        );
        let finished_at = detail
            .attempt
            .finished_at
            .as_deref()
            .expect("finalization timestamp");
        assert_ne!(finished_at, started_at);
        assert!(!detail.artifacts.is_empty());
        assert!(detail
            .artifacts
            .iter()
            .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
    }
    #[test]
    fn pre_execution_failure_uses_attempt_owned_evidence_only() {
        let root = scratch("reused-output");
        let jobs_root = root.join("harbor-jobs");
        let task = HarborTaskSpec {
            task_id: "task".to_string(),
            task_dir: "task".to_string(),
        };
        let run_dir = harbor_job_dir(&jobs_root, &task.task_id).expect("Harbor job path");
        std::fs::create_dir_all(&run_dir).expect("prior Harbor output");
        let stale = run_dir.join("prior-output.txt");
        std::fs::write(&stale, "previous attempt").expect("stale output");

        let result = harbor_reliability_result(
            &harbor_config(),
            &task,
            Path::new("task"),
            &jobs_root,
            "harbor_spawn_failed",
            "fake Harbor was unavailable",
            0,
        )
        .expect("reliability result");
        assert!(stale.exists(), "unrelated prior output must survive");
        assert!(result
            .artifacts
            .iter()
            .all(|path| !path.ends_with("prior-output.txt")));
        assert!(result
            .artifacts
            .iter()
            .all(|path| path.contains("_census-reliability-harbor-exec-")));
        assert_eq!(result.artifacts.len(), 2);
    }

    #[test]
    fn readable_harbor_files_opens_sparse_files_without_buffering() {
        let root = scratch("sparse-readable");
        let verifier = root.join("verifier");
        std::fs::create_dir_all(&verifier).expect("verifier directory");
        let path = verifier.join("test-stdout.txt");
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .expect("sparse file");
        file.set_len(1u64 << 40).expect("sparse file length");
        drop(file);

        ensure_harbor_trial_evidence_readable(&root).expect("sparse evidence open");
        assert_eq!(
            readable_harbor_files(&root),
            vec![path.display().to_string()]
        );
    }
}
