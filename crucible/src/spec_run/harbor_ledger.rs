use super::attempt_lease::with_attempt_execution_lease;
use super::harbor_runner::{HarborTaskResult, REQUIRED_HARBOR_VERSION};
use super::*;

static HARBOR_EXECUTION_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub(super) fn harbor_execution_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let counter = HARBOR_EXECUTION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("harbor-exec-{millis}-{}-{counter}", std::process::id())
}

pub(super) struct RegisteredHarborTask {
    pub(super) task: HarborTaskSpec,
    pub(super) task_dir: PathBuf,
    pub(super) started_at: String,
    pub(super) registration: crate::run_store::ledger::AttemptRegistration,
}

pub(super) struct NativeHarborLedger {
    db_path: PathBuf,
    out: PathBuf,
    config: HarborRunConfig,
    jobs_root: PathBuf,
    attempts: Vec<RegisteredHarborTask>,
}

impl NativeHarborLedger {
    pub(super) fn new(
        db_path: PathBuf,
        out: PathBuf,
        config: HarborRunConfig,
        jobs_root: PathBuf,
    ) -> Self {
        Self {
            db_path,
            out,
            config,
            jobs_root,
            attempts: Vec::new(),
        }
    }

    pub(super) fn register_one(
        &mut self,
        spec: &EvalSpec,
        spec_path: &Path,
        execution_id: &str,
        task: &HarborTaskSpec,
    ) -> anyhow::Result<usize> {
        let registration = harbor_registration(spec, spec_path, execution_id, &self.config, task)?;
        let started_at = now_rfc3339();
        crate::run_store::ledger::register_attempt(&self.db_path, &registration)?;
        let attempt_index = self.attempts.len();
        self.attempts.push(RegisteredHarborTask {
            task: task.clone(),
            task_dir: resolve_spec_path(spec_path, &task.task_dir),
            started_at,
            registration,
        });
        Ok(attempt_index)
    }

    pub(super) fn register_all(
        &mut self,
        spec: &EvalSpec,
        spec_path: &Path,
        execution_id: &str,
        tasks: &[&HarborTaskSpec],
    ) -> anyhow::Result<()> {
        for task in tasks {
            self.register_one(spec, spec_path, execution_id, task)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn attempts(&self) -> &[RegisteredHarborTask] {
        &self.attempts
    }

    pub(super) fn with_execution<T>(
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

    pub(super) fn finalize_one(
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

    pub(super) fn fail_with_cleanup<T, F>(
        &self,
        start: usize,
        failure_code: &str,
        error: anyhow::Error,
        build_failure: F,
    ) -> anyhow::Result<T>
    where
        F: FnMut(&HarborTaskSpec, &Path, &str, &str) -> anyhow::Result<HarborTaskResult>,
    {
        match self.finalize_remaining(start, failure_code, &error.to_string(), build_failure) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!(
                "finalizing remaining Harbor attempts failed: {cleanup_error}"
            ))),
        }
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

    fn finalize_remaining<F>(
        &self,
        start: usize,
        failure_code: &str,
        message: &str,
        mut build_failure: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(&HarborTaskSpec, &Path, &str, &str) -> anyhow::Result<HarborTaskResult>,
    {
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
                build_failure(&attempt.task, &attempt.task_dir, failure_code, message)
                    .and_then(|result| self.finalize_result(attempt, &result, None))
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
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

#[cfg(test)]
mod tests {
    use super::*;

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

    fn harbor_task(task_id: &str) -> HarborTaskSpec {
        HarborTaskSpec {
            task_id: task_id.to_string(),
            task_dir: task_id.to_string(),
        }
    }

    fn completed_result(task: &HarborTaskSpec) -> HarborTaskResult {
        HarborTaskResult {
            task_id: task.task_id.clone(),
            task_dir: task.task_dir.clone(),
            agent: "agent".to_string(),
            harbor_task_ref: task.task_dir.clone(),
            passed: Some(true),
            reward: Some(1.0),
            reward_breakdown: serde_json::Value::Null,
            reliability_failure: None,
            latency_ms: 0,
            verifier_summary: None,
            artifacts: Vec::new(),
            evidence_json: serde_json::Value::Null,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "crucible-harbor-ledger-adapter-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch directory");
        root
    }

    #[test]
    fn live_serial_batch_registers_each_task_at_its_execution_boundary() {
        let root = scratch("live-serial");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("output directory");
        let db = root.join("ledger.sqlite");
        let spec = harbor_spec();
        let config = harbor_config();
        let first = harbor_task("first");
        let second = harbor_task("second");
        let execution_id = "live-serial";
        let second_id = harbor_registration(
            &spec,
            Path::new("spec.json"),
            execution_id,
            &config,
            &second,
        )
        .expect("second Harbor registration")
        .identity
        .attempt_id;
        let mut ledger =
            NativeHarborLedger::new(db.clone(), out.clone(), config, out.join("harbor-jobs"));
        let mut provider_launches = 0;

        let first_index = ledger
            .register_one(&spec, Path::new("spec.json"), execution_id, &first)
            .expect("first task registration");
        let first_id = ledger.attempts[first_index]
            .registration
            .identity
            .attempt_id
            .clone();
        let first_result = ledger
            .with_execution(first_index, |_| {
                provider_launches += 1;
                let active = crate::run_store::ledger::show_attempt(&db, &first_id)
                    .expect("first task is registered before provider launch");
                assert_eq!(active.attempt.status, "registered");
                assert!(
                    crate::run_store::ledger::show_attempt(&db, &second_id).is_err(),
                    "later serial task must not be registered yet"
                );
                rusqlite::Connection::open(&db)
                    .expect("open Harbor ledger")
                    .execute("UPDATE eval_attempts SET updated_at_unix_ms = 0", [])
                    .expect("simulate stale cutoff during first task");
                assert_eq!(
                    crate::run_store::ledger::reconcile_stale_attempts(&db, i64::MAX)
                        .expect("reconcile during first task"),
                    0
                );
                Ok(completed_result(&first))
            })
            .expect("first task execution");
        ledger
            .finalize_one(first_index, &first_result, Some(REQUIRED_HARBOR_VERSION))
            .expect("first task finalization");

        let second_index = ledger
            .register_one(&spec, Path::new("spec.json"), execution_id, &second)
            .expect("second task registration");
        let second_result = ledger
            .with_execution(second_index, |_| {
                provider_launches += 1;
                let queued = crate::run_store::ledger::show_attempt(&db, &second_id)
                    .expect("second task is registered before provider launch");
                assert_eq!(queued.attempt.status, "registered");
                Ok(completed_result(&second))
            })
            .expect("second task execution");
        ledger
            .finalize_one(second_index, &second_result, Some(REQUIRED_HARBOR_VERSION))
            .expect("second task finalization");

        assert_eq!(provider_launches, 2);
        for attempt_id in [&first_id, &second_id] {
            let detail = crate::run_store::ledger::show_attempt(&db, attempt_id)
                .expect("terminal Harbor attempt");
            assert_eq!(detail.attempt.status, "completed");
            assert_eq!(detail.attempt.outcome, "pass");
        }
    }

    #[test]
    fn abandoned_harbor_registration_reconciles_to_lost() {
        let root = scratch("abandoned");
        let out = root.join("out");
        std::fs::create_dir_all(&out).expect("output directory");
        let db = root.join("ledger.sqlite");
        let mut ledger = NativeHarborLedger::new(
            db.clone(),
            out.clone(),
            harbor_config(),
            out.join("harbor-jobs"),
        );
        let attempt_index = ledger
            .register_one(
                &harbor_spec(),
                Path::new("spec.json"),
                "abandoned",
                &harbor_task("queued"),
            )
            .expect("abandoned Harbor registration");
        let attempt_id = ledger.attempts[attempt_index]
            .registration
            .identity
            .attempt_id
            .clone();
        rusqlite::Connection::open(&db)
            .expect("open Harbor ledger")
            .execute(
                "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = ?1",
                rusqlite::params![&attempt_id],
            )
            .expect("age abandoned Harbor registration");

        assert_eq!(
            crate::run_store::ledger::reconcile_stale_attempts(&db, i64::MAX)
                .expect("reconcile abandoned Harbor registration"),
            1
        );
        let detail =
            crate::run_store::ledger::show_attempt(&db, &attempt_id).expect("lost Harbor attempt");
        assert_eq!(detail.attempt.status, "lost");
        assert_eq!(detail.attempt.outcome, "unknown");
        assert_eq!(
            detail.attempt.failure_code.as_deref(),
            Some("stale_attempt")
        );
    }

    #[test]
    fn registration_captures_spec_and_git_provenance() {
        let spec = harbor_spec();
        let spec_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("spec_run")
            .join("harbor_ledger.rs");
        let registration = harbor_registration(
            &spec,
            &spec_path,
            "provenance",
            &harbor_config(),
            &harbor_task("task"),
        )
        .expect("Harbor registration");

        assert_eq!(
            registration.definition.definition,
            serde_json::to_value(&spec).unwrap()
        );
        assert_eq!(
            registration.treatment.model_provider.as_deref(),
            Some("provider")
        );
        assert_eq!(
            registration.treatment.model_name.as_deref(),
            Some("provider/model")
        );
        assert!(!registration
            .definition
            .source_repo
            .expect("git-backed spec repository")
            .is_empty());
        let revision = registration
            .definition
            .source_revision
            .expect("git-backed spec revision");
        assert_eq!(revision.len(), 40);
        assert!(revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn declared_artifacts_must_exist_and_stay_under_output() {
        let root = scratch("artifact-boundary");
        let mut result = completed_result(&harbor_task("task"));
        result.artifacts = vec![root.join("missing.txt").display().to_string()];
        let missing =
            harbor_artifact_paths(&root, &result).expect_err("missing declared artifact must fail");
        assert!(missing
            .to_string()
            .contains("resolving declared Harbor artifact"));

        let outside = root.with_file_name("crucible-harbor-ledger-adapter-outside");
        std::fs::write(&outside, "outside").expect("outside artifact");
        result.artifacts = vec![outside.display().to_string()];
        let escaping = harbor_artifact_paths(&root, &result)
            .expect_err("escaping declared artifact must fail");
        assert!(escaping.to_string().contains("outside run output root"));
        let _ = std::fs::remove_file(outside);
    }
}
