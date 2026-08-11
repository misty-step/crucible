use super::attempt_lease::with_attempt_execution_lease;
use super::*;

static ORDINARY_EXECUTION_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub(super) enum OrdinaryFailureTransition {
    Execution {
        attempt_id: String,
        message: String,
    },
    Persistence {
        report_path: String,
        message: String,
    },
}

pub(super) fn ordinary_failure_outcome(
    transition: OrdinaryFailureTransition,
) -> crate::run_store::ledger::TerminalOutcome {
    let (failure_class, failure_code, kind, path, reason) = match transition {
        OrdinaryFailureTransition::Execution {
            attempt_id,
            message,
        } => (
            "execution",
            "runner_execution_failed",
            "ordinary_execution_error",
            attempt_id,
            message,
        ),
        OrdinaryFailureTransition::Persistence {
            report_path,
            message,
        } => (
            "infrastructure",
            "run_persistence_failed",
            "run_persistence_failed",
            report_path,
            message,
        ),
    };
    let mut outcome = crate::run_store::ledger::TerminalOutcome::failed(
        failure_class.to_string(),
        failure_code.to_string(),
        Some(true),
    )
    .expect("ordinary failure transition must be valid");
    outcome.finished_at = Some(now_rfc3339());
    outcome.missing_artifacts = vec![crate::run_store::ledger::MissingArtifact {
        kind: kind.to_string(),
        path,
        reason,
    }];
    outcome
}

fn terminal_outcome(
    spec: &EvalSpec,
    report: &RunReport,
    source: OrdinarySourceOutcome,
) -> anyhow::Result<crate::run_store::ledger::TerminalOutcome> {
    let eval = report
        .evals
        .first()
        .context("ordinary run report has no eval result")?;
    let (input, output) = (source.usage.input_tokens, source.usage.output_tokens);
    Ok(crate::run_store::ordinary_terminal_outcome(
        crate::run_store::OrdinaryTerminalInput {
            eval,
            reliability: source.reliability,
            allowed_for_quality: source.allowed_for_quality,
            observed_model_provider: source.observed_model_provider,
            observed_model_name: source.observed_model_name,
            observed_reasoning_effort: None,
            observed_harness_name: source.observed_harness_name,
            observed_harness_version: None,
            observed_composition: None,
            judge_calibration_status: source.judge_calibration_status,
            usage: crate::run_store::ledger::UsageFields {
                input_tokens: input,
                output_tokens: output,
                cost_usd: source.usage.cost_usd,
                latency_ms: Some(source.usage.latency_ms),
                ..crate::run_store::ledger::UsageFields::default()
            },
            decision: Some(spec.decision.clone()),
        },
    ))
}

fn native_harbor_aggregate_terminal(
    spec: &EvalSpec,
    spec_path: &Path,
    report: &RunReport,
) -> anyhow::Result<(
    crate::run_store::ledger::AttemptRegistration,
    crate::run_store::ledger::TerminalOutcome,
)> {
    use crate::run_store::ledger::{
        AttemptIdentity, AttemptRegistration, NormalizedDefinition, RequestedTreatment, UsageFields,
    };

    let runner = spec
        .runner
        .as_ref()
        .context("native Harbor aggregate requires a runner")?;
    let CorpusSpec::HarborTasks { config, .. } = &runner.corpus else {
        anyhow::bail!("native Harbor aggregate requires corpus.source=harbor_tasks");
    };
    let eval = report
        .evals
        .first()
        .context("native Harbor aggregate report has no eval result")?;
    let benchmark_id = spec_id(spec, spec_path);
    let report_digest =
        crate::runner_exchange::canonical_json_sha256(report, "native Harbor aggregate report")?;
    let attempt_id = format!("harbor-aggregate:{report_digest}");
    let reasoning_effort = config
        .agent_kwargs
        .get("reasoning_effort")
        .or_else(|| config.agent_kwargs.get("thinking"))
        .cloned();
    let model_provider = config
        .model
        .as_deref()
        .and_then(|model| model.split_once('/'))
        .map(|(provider, _)| provider.to_string());
    let requested = serde_json::json!({
        "runner_kind": "harbor_task",
        "agent": config.agent,
        "agent_import_path": config.agent_import_path,
        "model_name": config.model,
        "composition": config.agent_kwargs.get("composition"),
        "reasoning_effort": reasoning_effort,
        "network_authority": if config.agent_allowed_hosts.is_empty() { "task_manifest" } else { "agent_allowlist" },
        "agent_allowed_hosts": config.agent_allowed_hosts,
        "resource_envelope": config.resource_envelope,
        "harbor_version": super::harbor_runner::REQUIRED_HARBOR_VERSION,
        "job_timeout_ms": config.job_timeout_ms,
    });
    let (source_revision, source_repo) = crate::run_store::git_provenance(spec_path.to_str());
    let registration = AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: attempt_id.clone(),
            idempotency_key: attempt_id,
            source: "native_harbor".to_string(),
            benchmark_id: benchmark_id.clone(),
            task_id: None,
        },
        definition: NormalizedDefinition {
            eval_id: benchmark_id,
            schema_version: Some(spec.schema_version.clone()),
            definition: serde_json::to_value(spec)?,
            source_repo,
            source_revision,
        },
        treatment: RequestedTreatment {
            model_provider: model_provider.clone(),
            model_name: config.model.clone(),
            reasoning_effort: reasoning_effort.clone(),
            harness_name: Some(config.agent.clone()),
            harness_version: Some(super::harbor_runner::REQUIRED_HARBOR_VERSION.to_string()),
            composition: config.agent_kwargs.get("composition").cloned(),
            requested,
        },
        request_envelope: None,
    };
    let outcome =
        crate::run_store::ordinary_terminal_outcome(crate::run_store::OrdinaryTerminalInput {
            eval,
            reliability: None,
            allowed_for_quality: true,
            observed_model_provider: model_provider,
            observed_model_name: config.model.clone(),
            observed_reasoning_effort: reasoning_effort,
            observed_harness_name: Some(config.agent.clone()),
            observed_harness_version: None,
            observed_composition: config.agent_kwargs.get("composition").cloned(),
            judge_calibration_status: None,
            usage: UsageFields::default(),
            decision: Some(spec.decision.clone()),
        });
    Ok((registration, outcome))
}

fn persist_native_harbor_aggregate_report(
    db_path: &Path,
    spec: &EvalSpec,
    spec_path: &Path,
    report: &RunReport,
) -> anyhow::Result<crate::run_store::PersistedReport> {
    let (registration, terminal_outcome) =
        native_harbor_aggregate_terminal(spec, spec_path, report)?;
    crate::run_store::ledger::register_attempt(db_path, &registration)?;
    persist_registered_report(db_path, report, &registration, &terminal_outcome)
}

/// Register one ordinary key-recall, prompt-benchmark, or agentic-judge attempt
/// before the runner performs any provider or corpus work. Harbor owns its
/// per-task registrations separately.
pub(crate) fn register_ordinary_attempt(
    db_path: &Path,
    spec: &EvalSpec,
    spec_path: &Path,
    options: &RunOptions,
) -> anyhow::Result<Option<crate::run_store::ledger::AttemptRegistration>> {
    let Some(runner) = spec.runner.as_ref() else {
        return Ok(None);
    };
    if !matches!(
        runner.kind,
        RunnerKind::KeyRecall | RunnerKind::PromptBenchmark | RunnerKind::AgenticJudge
    ) {
        return Ok(None);
    }
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let counter = ORDINARY_EXECUTION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let attempt_id = format!(
        "ordinary:{}-{}-{}:{}",
        std::process::id(),
        millis,
        counter,
        spec_id(spec, spec_path)
    );
    let registration = ordinary_registration(spec, spec_path, options, attempt_id)?;
    crate::run_store::ledger::register_attempt(db_path, &registration)?;
    Ok(Some(registration))
}

/// Record a handled ordinary execution error while preserving the registered
/// attempt for stale reconciliation when the process itself dies.
pub(crate) fn finalize_ordinary_failure(
    db_path: &Path,
    out: &Path,
    registration: &crate::run_store::ledger::AttemptRegistration,
    error: &anyhow::Error,
) -> anyhow::Result<()> {
    let outcome = ordinary_failure_outcome(OrdinaryFailureTransition::Execution {
        attempt_id: registration.identity.attempt_id.clone(),
        message: truncate_for_error(&error.to_string()),
    });
    crate::run_store::ledger::finalize_attempt(db_path, registration, &outcome, out)?;
    Ok(())
}

/// Persist a registered ordinary report and close the registration on any
/// handled persistence error, preserving both errors when finalization fails.
fn persist_registered_report(
    db_path: &Path,
    report: &RunReport,
    registration: &crate::run_store::ledger::AttemptRegistration,
    terminal_outcome: &crate::run_store::ledger::TerminalOutcome,
) -> anyhow::Result<crate::run_store::PersistedReport> {
    let persistence_error = match crate::run_store::persist_report_with_registration(
        db_path,
        report,
        registration,
        terminal_outcome,
    ) {
        Ok(stored) => return Ok(stored),
        Err(error) => error,
    };
    let outcome = ordinary_failure_outcome(OrdinaryFailureTransition::Persistence {
        report_path: Path::new(&report.output_dir)
            .join("run-report.json")
            .display()
            .to_string(),
        message: truncate_for_error(&persistence_error.to_string()),
    });
    match crate::run_store::ledger::finalize_attempt(
        db_path,
        registration,
        &outcome,
        Path::new(&report.output_dir),
    ) {
        Ok(_) => Err(persistence_error),
        Err(finalization_error) => Err(persistence_error.context(format!(
            "terminal finalization failed: {finalization_error}"
        ))),
    }
}

/// Register, execute, finalize handled failures, and persist one run.
/// Harbor keeps its per-task registrations and adds one completed aggregate here.
pub(crate) fn run_and_persist_loaded_spec(
    db_path: &Path,
    spec: &EvalSpec,
    spec_path: &Path,
    out: Option<&Path>,
    options: &RunOptions,
    harbor_task_ids: &[String],
) -> anyhow::Result<(RunReport, crate::run_store::PersistedReport)> {
    let registration = register_ordinary_attempt(db_path, spec, spec_path, options)?;
    let output_dir = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_output_dir_for_spec(spec, spec_path));
    let report_result = if let Some(registration) = registration.as_ref() {
        with_attempt_execution_lease(db_path, registration, || {
            run_loaded_spec_with_harbor_tasks(
                db_path,
                spec,
                spec_path,
                Some(&output_dir),
                options,
                harbor_task_ids,
            )
        })
    } else {
        run_loaded_spec_with_harbor_tasks(
            db_path,
            spec,
            spec_path,
            Some(&output_dir),
            options,
            harbor_task_ids,
        )
    };
    let execution = match report_result {
        Ok(execution) => execution,
        Err(error) => {
            if let Some(registration) = registration.as_ref() {
                finalize_ordinary_failure(db_path, &output_dir, registration, &error)?;
            }
            return Err(error);
        }
    };
    match execution {
        LoadedSpecExecution::Ordinary(result) => {
            let result = *result;
            let registration = registration
                .as_ref()
                .context("ordinary execution completed without its registration")?;
            let terminal_outcome = terminal_outcome(spec, &result.report, result.outcome)?;
            let stored = persist_registered_report(
                db_path,
                &result.report,
                registration,
                &terminal_outcome,
            )?;
            Ok((result.report, stored))
        }
        LoadedSpecExecution::Harbor(report) => {
            let stored = persist_native_harbor_aggregate_report(db_path, spec, spec_path, &report)?;
            Ok((report, stored))
        }
    }
}

pub(super) fn ordinary_registration(
    spec: &EvalSpec,
    spec_path: &Path,
    options: &RunOptions,
    attempt_id: String,
) -> anyhow::Result<crate::run_store::ledger::AttemptRegistration> {
    use crate::run_store::ledger::{AttemptIdentity, NormalizedDefinition, RequestedTreatment};

    let runner = spec
        .runner
        .as_ref()
        .context("ordinary registration requires a runner")?;
    let benchmark_id = spec_id(spec, spec_path);
    let mut definition = serde_json::to_value(spec)?;
    if let Some(corpus) = definition
        .pointer_mut("/runner/corpus")
        .and_then(serde_json::Value::as_object_mut)
    {
        corpus.remove("config");
    }
    let (provider, model, harness_name, requested) = match (&runner.kind, &runner.corpus) {
        (RunnerKind::PromptBenchmark, CorpusSpec::PromptBenchmark { config, .. }) => {
            let config = prompt_config_with_overrides(config, options);
            let provider = serde_json::to_value(config.provider)?
                .as_str()
                .map(str::to_string);
            let requested = serde_json::json!({
                "runner_kind": "prompt_benchmark",
                "model_provider": provider.clone(),
                "model_name": config.model.clone(),
                "system_prompt_hash": stable_hash_bytes([config.system_prompt.as_bytes()]),
                "temperature": config.temperature,
                "max_output_units": config.max_output_units,
                "harness_name": config.harness.clone(),
                "tool_allowlist": config.tool_allowlist.clone(),
                "prompt_variant": options.prompt_variant.clone(),
            });
            (provider, Some(config.model), config.harness, requested)
        }
        (RunnerKind::AgenticJudge, CorpusSpec::AgenticJudge { config, .. }) => {
            let provider = serde_json::to_value(config.provider)?
                .as_str()
                .map(str::to_string);
            let requested = serde_json::json!({
                "runner_kind": "agentic_judge",
                "model_provider": provider.clone(),
                "model_name": config.model.clone(),
                "judge_prompt_hash": stable_hash_bytes([config.judge_prompt.as_bytes()]),
                "temperature": config.temperature,
                "harness_name": config.harness.clone(),
                "tool_allowlist": config.tool_allowlist.clone(),
                "generator_model": config.generator_model.clone(),
                "format_sensitivity_check": config.format_sensitivity_check,
            });
            (
                provider,
                Some(config.model.clone()),
                config.harness.clone(),
                requested,
            )
        }
        (RunnerKind::KeyRecall, _) => (
            None,
            None,
            None,
            serde_json::json!({"runner_kind": "key_recall"}),
        ),
        _ => anyhow::bail!(
            "ordinary registration does not support runner {:?}",
            runner.kind
        ),
    };
    let (source_revision, source_repo) = crate::run_store::git_provenance(spec_path.to_str());
    Ok(crate::run_store::ledger::AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: attempt_id.clone(),
            idempotency_key: attempt_id,
            source: "crucible.spec_run".to_string(),
            benchmark_id: benchmark_id.clone(),
            task_id: None,
        },
        definition: NormalizedDefinition {
            eval_id: benchmark_id,
            schema_version: Some(spec.schema_version.clone()),
            definition,
            source_repo,
            source_revision,
        },
        treatment: RequestedTreatment {
            model_provider: provider,
            model_name: model,
            reasoning_effort: None,
            harness_name,
            harness_version: None,
            composition: None,
            requested,
        },
        request_envelope: None,
    })
}
