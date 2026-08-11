//! Declared `EvalSpec` execution for the first real benchmark surface.
//!
//! This is intentionally narrower than a general runner framework. It executes
//! the first load-bearing spec shape Crucible needs now: key recall over
//! Daedalus PR-review `trials.jsonl` corpora and fresh Cerberus review artifacts
//! handed off with receipt bundles. New runner families should earn their own
//! explicit branch in the spec schema and here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::BufRead;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use crucible_core::{
    agreement, cohen_kappa, findings_from_artifact, harbor_outcome, harbor_reliability_policy,
    judge_licence_key, probe_drift, schema_valid, shares_model_family, to_key_findings,
    AgenticJudgeConfig, AgenticJudgeTask, AggregationMethod, CalibrationRecord,
    CerberusReceiptTask, ConfusionMatrix, CorpusSpec, EvalSpec, ExpectedKey, GraderKind,
    HarborOutcome, HarborRunConfig, HarborTaskSpec, IntervalMethod, KeyFinding, ModelProvider,
    PromptBenchmarkTask, PromptExpectation, PromptModelConfig, ResourceEnvelope, RunnerKind,
    RunnerSpec, Trace, TraceStep, CALIBRATION_RECORD_SCHEMA, HARBOR_TRIAL_RECEIPT_SCHEMA,
    TRACE_SCHEMA,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::eval_run::{write_json, EvalReport, PassAtKScore, RunReport, Score, RUN_REPORT_SCHEMA};
use crate::run_store::{stable_hash_bytes, ReliabilityFailure};
use crate::runner_exchange::{
    canonical_agent_allowed_hosts_digest, canonical_agent_kwargs_digest,
    validate_sorted_unique_harbor_hosts,
};
use crate::wilson_score;
mod harbor_runner;
#[cfg(test)]
use harbor_runner::run_harbor_task;
use harbor_runner::run_harbor_task_with_selection;
#[cfg(test)]
use harbor_runner::{
    build_harbor_command, prepare_harbor_job_dir, read_harbor_trial_result,
    require_harbor_mount_under_home, truncate_for_summary, HARBOR_SAFE_ENV_KEYS,
};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RunOptions {
    pub prompt_model: Option<String>,
    pub prompt_system_prompt: Option<String>,
    pub prompt_max_output_units: Option<u32>,
    pub prompt_temperature: Option<u32>,
    /// Named prompt variant selected by a matrix run; persisted in evidence.
    pub prompt_variant: Option<String>,
    /// Database used by native Harbor's durable per-task attempts.
    pub ledger_db_path: Option<PathBuf>,
}

impl RunOptions {
    pub(crate) fn with_prompt_model(model: impl Into<String>) -> Self {
        Self {
            prompt_model: Some(model.into()),
            ..Self::default()
        }
    }

    pub(crate) fn with_prompt_variant(variant: impl Into<String>) -> Self {
        Self {
            prompt_variant: Some(variant.into()),
            ..Self::default()
        }
    }

    pub(crate) fn with_ledger_db_path(mut self, db_path: &Path) -> Self {
        self.ledger_db_path = Some(db_path.to_path_buf());
        self
    }
}

#[derive(Debug)]
struct OrdinaryEvalResult {
    eval: EvalReport,
    terminal_outcome: crate::run_store::ledger::TerminalOutcome,
}

impl Deref for OrdinaryEvalResult {
    type Target = EvalReport;

    fn deref(&self) -> &Self::Target {
        &self.eval
    }
}

#[derive(Debug)]
enum RunnerExecution {
    Ordinary(Box<OrdinaryEvalResult>),
    Harbor(Box<EvalReport>),
}

#[derive(Debug)]
struct OrdinaryExecutionResult {
    report: RunReport,
    terminal_outcome: crate::run_store::ledger::TerminalOutcome,
}

#[derive(Debug)]
enum LoadedSpecExecution {
    Ordinary(Box<OrdinaryExecutionResult>),
    Harbor(RunReport),
}

enum OrdinaryFailureTransition {
    Execution {
        attempt_id: String,
        message: String,
    },
    Persistence {
        report_path: String,
        message: String,
    },
}

fn ordinary_failure_outcome(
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
    crate::run_store::ledger::TerminalOutcome {
        status: "failed".to_string(),
        outcome: "unknown".to_string(),
        quality_eligible: false,
        failure_class: Some(failure_class.to_string()),
        failure_code: Some(failure_code.to_string()),
        retryable: Some(true),
        finished_at: Some(now_rfc3339()),
        missing_artifacts: vec![crate::run_store::ledger::MissingArtifact {
            kind: kind.to_string(),
            path,
            reason,
        }],
        ..crate::run_store::ledger::TerminalOutcome::default()
    }
}

fn model_provider_label(provider: ModelProvider) -> &'static str {
    match provider {
        ModelProvider::OpenRouter => "open_router",
    }
}

fn consistent_response_model<'a>(models: impl Iterator<Item = Option<&'a str>>) -> Option<String> {
    let mut models = models.flatten().filter(|model| !model.is_empty());
    let first = models.next()?;
    models
        .all(|model| model == first)
        .then(|| first.to_string())
}

fn usage_from_model_calls(
    calls: impl Iterator<Item = (Option<u64>, Option<u64>, Option<f64>, u64)>,
) -> crate::run_store::ledger::UsageFields {
    let mut input_tokens = None;
    let mut output_tokens = None;
    let mut cost_usd = None;
    let mut latency_ms = 0u64;
    for (input, output, cost, latency) in calls {
        if let Some(input) = input {
            input_tokens = Some(input_tokens.unwrap_or(0u64).saturating_add(input));
        }
        if let Some(output) = output {
            output_tokens = Some(output_tokens.unwrap_or(0u64).saturating_add(output));
        }
        if let Some(cost) = cost {
            cost_usd = Some(cost_usd.unwrap_or(0.0) + cost);
        }
        latency_ms = latency_ms.saturating_add(latency);
    }
    crate::run_store::ledger::UsageFields {
        input_tokens,
        output_tokens,
        cost_usd,
        latency_ms: Some(latency_ms),
        ..crate::run_store::ledger::UsageFields::default()
    }
}

#[derive(Default)]
struct OrdinaryTerminalMetadata {
    reliability: Option<(String, String, bool)>,
    allowed_for_quality: bool,
    observed_model_provider: Option<String>,
    observed_model_name: Option<String>,
    observed_harness_name: Option<String>,
    judge_calibration_status: Option<String>,
    usage: crate::run_store::ledger::UsageFields,
}

fn ordinary_eval_result(
    spec: &EvalSpec,
    eval: EvalReport,
    metadata: OrdinaryTerminalMetadata,
) -> OrdinaryEvalResult {
    let terminal_outcome =
        crate::run_store::ordinary_terminal_outcome(crate::run_store::OrdinaryTerminalInput {
            eval: &eval,
            reliability: metadata.reliability,
            allowed_for_quality: metadata.allowed_for_quality,
            observed_model_provider: metadata.observed_model_provider,
            observed_model_name: metadata.observed_model_name,
            observed_reasoning_effort: None,
            observed_harness_name: metadata.observed_harness_name,
            observed_harness_version: None,
            observed_composition: None,
            judge_calibration_status: metadata.judge_calibration_status,
            usage: metadata.usage,
            decision: Some(spec.decision.clone()),
        });
    OrdinaryEvalResult {
        eval,
        terminal_outcome,
    }
}
static ORDINARY_EXECUTION_COUNTER: AtomicUsize = AtomicUsize::new(0);
const LIVE_ATTEMPT_LEASE_MS: u64 = 60 * 60 * 1_000;
const LIVE_ATTEMPT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

fn with_attempt_execution_lease<T>(
    db_path: &Path,
    registration: &crate::run_store::ledger::AttemptRegistration,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let claimed = crate::run_store::ledger::claim_registered_attempt(
        db_path,
        registration,
        LIVE_ATTEMPT_LEASE_MS,
    )?;
    if !claimed.execution_claimed {
        anyhow::bail!(
            "attempt {} is already claimed or terminal ({})",
            registration.identity.attempt_id,
            claimed.status
        )
    }

    let (stop_sender, stop_receiver) = mpsc::sync_channel(1);
    let heartbeat_db = db_path.to_path_buf();
    let heartbeat_registration = registration.clone();
    let heartbeat = thread::Builder::new()
        .name("crucible-attempt-heartbeat".to_string())
        .spawn(move || -> anyhow::Result<()> {
            loop {
                match stop_receiver.recv_timeout(LIVE_ATTEMPT_HEARTBEAT_INTERVAL) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !crate::run_store::ledger::renew_attempt_execution(
                            &heartbeat_db,
                            &heartbeat_registration,
                            LIVE_ATTEMPT_LEASE_MS,
                        )? {
                            anyhow::bail!(
                                "attempt {} execution lease expired before work completed",
                                heartbeat_registration.identity.attempt_id
                            )
                        }
                    }
                }
            }
        })
        .context("spawning attempt execution heartbeat")?;

    let operation_result = operation();
    let _ = stop_sender.send(());
    let heartbeat_result = match heartbeat.join() {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("attempt execution heartbeat panicked")),
    };
    match (operation_result, heartbeat_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(heartbeat_error)) => {
            Err(error.context(format!("attempt heartbeat failed: {heartbeat_error}")))
        }
    }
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
pub(crate) fn persist_registered_report(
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

/// Register, execute, finalize handled failures, and persist one ordinary run.
/// Harbor keeps its per-task registrations inside the Harbor runner.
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
                spec,
                spec_path,
                Some(&output_dir),
                options,
                harbor_task_ids,
            )
        })
    } else {
        run_loaded_spec_with_harbor_tasks(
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
            let stored = persist_registered_report(
                db_path,
                &result.report,
                registration,
                &result.terminal_outcome,
            )?;
            Ok((result.report, stored))
        }
        LoadedSpecExecution::Harbor(report) => {
            let stored = crate::run_store::persist_report(db_path, &report)?;
            Ok((report, stored))
        }
    }
}

fn ordinary_registration(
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

fn run_loaded_spec_with_harbor_tasks(
    spec: &EvalSpec,
    spec_path: &Path,
    out: Option<&Path>,
    options: &RunOptions,
    harbor_task_ids: &[String],
) -> anyhow::Result<LoadedSpecExecution> {
    let out = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_output_dir_for_spec(spec, spec_path));
    std::fs::create_dir_all(&out)
        .with_context(|| format!("creating run output directory {}", out.display()))?;

    let runner = spec.runner.as_ref().with_context(|| {
        format!(
            "spec {} is definition-only: it has no executable runner declaration",
            spec_path.display()
        )
    })?;
    let execution =
        run_runner_with_harbor_tasks(spec, runner, spec_path, &out, options, harbor_task_ids)?;
    let (eval, terminal_outcome) = match execution {
        RunnerExecution::Ordinary(result) => {
            let result = *result;
            (result.eval, Some(result.terminal_outcome))
        }
        RunnerExecution::Harbor(eval) => (*eval, None),
    };
    let report = RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![eval],
    };
    write_json(&out.join("run-report.json"), &report)?;
    Ok(match terminal_outcome {
        Some(terminal_outcome) => {
            LoadedSpecExecution::Ordinary(Box::new(OrdinaryExecutionResult {
                report,
                terminal_outcome,
            }))
        }
        None => LoadedSpecExecution::Harbor(report),
    })
}

pub(crate) fn default_output_dir(spec_path: &Path) -> anyhow::Result<PathBuf> {
    let spec = load_spec(spec_path)?;
    Ok(default_output_dir_for_spec(&spec, spec_path))
}

pub(crate) fn load_spec(spec_path: &Path) -> anyhow::Result<EvalSpec> {
    let bytes = std::fs::read(spec_path)
        .with_context(|| format!("reading eval spec {}", spec_path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {} as a Crucible EvalSpec", spec_path.display()))
}

fn default_output_dir_for_spec(spec: &EvalSpec, spec_path: &Path) -> PathBuf {
    Path::new("runs/local").join(spec_id(spec, spec_path))
}

/// The grader kind a runner requires declared in `graders.graders` before it
/// will execute — the grading tier the runner actually performs, not an
/// aspiration. `key_recall`/`prompt_benchmark` grade deterministically;
/// `agentic_judge` makes the live judge call `GraderKind::Agentic` names.
pub(crate) fn required_grader_kind(runner_kind: RunnerKind) -> GraderKind {
    match runner_kind {
        RunnerKind::KeyRecall | RunnerKind::PromptBenchmark | RunnerKind::HarborTask => {
            GraderKind::Deterministic
        }
        RunnerKind::AgenticJudge => GraderKind::Agentic,
    }
}

/// The checks every runner enforces before it will make a call or read a
/// corpus — shared by the real bail path below and `crucible validate`
/// (backlog 014), so the two can never drift apart. Refuses (does not merely
/// warn) a spec that declares a runner kind's aggregation, uncertainty
/// method/confidence, or grader mix it cannot honor: backlog 014's "wired or
/// removed," applied to `aggregation`, `uncertainty.confidence`, and
/// `graders` (`fixtures` already flows into evaluation-card provenance;
/// `baselines` remains genuinely unenforced — not claimed honest here).
pub(crate) fn preflight_spec(spec: &EvalSpec, runner_kind: RunnerKind) -> anyhow::Result<()> {
    let label = runner_kind_label(runner_kind);
    spec.validate_prompt_variants()
        .with_context(|| format!("{label} runner prompt variant declaration is invalid"))?;
    if spec.aggregation != AggregationMethod::Proportion {
        anyhow::bail!(
            "{label} runner requires aggregation=proportion, got {:?}",
            spec.aggregation
        );
    }
    if spec.uncertainty.method != IntervalMethod::Wilson {
        anyhow::bail!(
            "{label} runner requires uncertainty.method=wilson, got {:?}",
            spec.uncertainty.method
        );
    }
    // The runner always computes a Wilson interval at 95% confidence
    // (main.rs's Z_95 = 1.96, hardcoded) regardless of what a spec declares.
    // A spec declaring anything else is a lie the runner used to tell by
    // silently ignoring the field; refuse instead.
    const HONORED_CONFIDENCE: f64 = 0.95;
    if (spec.uncertainty.confidence - HONORED_CONFIDENCE).abs() > f64::EPSILON {
        anyhow::bail!(
            "{label} runner only computes a {:.2} confidence Wilson interval; spec declares uncertainty.confidence={}",
            HONORED_CONFIDENCE,
            spec.uncertainty.confidence
        );
    }
    let required = required_grader_kind(runner_kind);
    if !spec
        .graders
        .graders
        .iter()
        .any(|grader| grader.kind == required)
    {
        let article = if matches!(required, GraderKind::Agentic) {
            "an"
        } else {
            "a"
        };
        anyhow::bail!(
            "{label} runner requires {article} {required:?} grader declared in graders.graders"
        );
    }
    if runner_kind == RunnerKind::HarborTask {
        if let Some(RunnerSpec {
            corpus: CorpusSpec::HarborTasks { config, .. },
            ..
        }) = spec.runner.as_ref()
        {
            harbor_runner::validate_harbor_agent_selection(config)?;
        }
    }
    Ok(())
}

fn runner_kind_label(kind: RunnerKind) -> &'static str {
    match kind {
        RunnerKind::KeyRecall => "key_recall",
        RunnerKind::PromptBenchmark => "prompt_benchmark",
        RunnerKind::AgenticJudge => "agentic_judge",
        RunnerKind::HarborTask => "harbor_task",
    }
}
#[cfg(test)]
fn run_runner(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    options: &RunOptions,
) -> anyhow::Result<EvalReport> {
    Ok(
        match run_runner_with_harbor_tasks(spec, runner, spec_path, out, options, &[])? {
            RunnerExecution::Ordinary(result) => result.eval,
            RunnerExecution::Harbor(eval) => *eval,
        },
    )
}

fn run_runner_with_harbor_tasks(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    options: &RunOptions,
    harbor_task_ids: &[String],
) -> anyhow::Result<RunnerExecution> {
    if !harbor_task_ids.is_empty() && runner.kind != RunnerKind::HarborTask {
        anyhow::bail!("--task is supported only with a harbor_task runner");
    }
    if options.prompt_model.is_some() && runner.kind != RunnerKind::PromptBenchmark {
        anyhow::bail!("model override can only be used with a prompt_benchmark runner");
    }
    match runner.kind {
        RunnerKind::KeyRecall => run_key_recall(spec, runner, spec_path, out)
            .map(|result| RunnerExecution::Ordinary(Box::new(result))),
        RunnerKind::PromptBenchmark => run_prompt_benchmark(spec, runner, spec_path, out, options)
            .map(|result| RunnerExecution::Ordinary(Box::new(result))),
        RunnerKind::AgenticJudge => run_agentic_judge(spec, runner, spec_path, out)
            .map(|result| RunnerExecution::Ordinary(Box::new(result))),
        RunnerKind::HarborTask => {
            run_harbor_task_with_selection(spec, runner, spec_path, out, options, harbor_task_ids)
                .map(|eval| RunnerExecution::Harbor(Box::new(eval)))
        }
    }
}

fn run_key_recall(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<OrdinaryEvalResult> {
    preflight_spec(spec, RunnerKind::KeyRecall)?;

    match &runner.corpus {
        CorpusSpec::DaedalusTrials {
            arena_dir,
            trials_jsonl,
            candidate_id,
            tasks,
        } => run_key_recall_daedalus(
            spec,
            runner,
            spec_path,
            out,
            arena_dir,
            trials_jsonl,
            candidate_id,
            tasks,
        ),
        CorpusSpec::CerberusReceiptBundles {
            candidate_id,
            tasks,
        } => run_key_recall_cerberus_receipts(spec, runner, spec_path, out, candidate_id, tasks),
        CorpusSpec::PromptBenchmark { .. }
        | CorpusSpec::AgenticJudge { .. }
        | CorpusSpec::HarborTasks { .. } => {
            anyhow::bail!("key_recall runner requires a key-recall corpus source")
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_key_recall_daedalus(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    arena_dir: &str,
    trials_jsonl: &str,
    candidate_id: &str,
    tasks: &[String],
) -> anyhow::Result<OrdinaryEvalResult> {
    let arena_dir_resolution = resolve_spec_path_with_alias(spec_path, arena_dir);
    let trials_jsonl_resolution = resolve_spec_path_with_alias(spec_path, trials_jsonl);
    let arena_dir = arena_dir_resolution.path;
    let trials_jsonl = trials_jsonl_resolution.path;
    let selected_tasks: HashSet<&str> = tasks.iter().map(String::as_str).collect();
    let mut seen_tasks: HashSet<String> = HashSet::new();

    let file = std::fs::File::open(&trials_jsonl)
        .with_context(|| format!("opening trials corpus {}", trials_jsonl.display()))?;
    let reader = std::io::BufReader::new(file);

    let mut task_results = Vec::new();
    let mut reliability_failure: Option<ReliabilityFailure> = None;
    let mut selected_trial_count = 0u64;

    for (line_no, line) in reader.lines().enumerate() {
        let line = line.with_context(|| {
            format!(
                "reading line {} from {}",
                line_no + 1,
                trials_jsonl.display()
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let trial: DaedalusTrial = serde_json::from_str(&line).with_context(|| {
            format!(
                "parsing line {} from {} as a Daedalus trial",
                line_no + 1,
                trials_jsonl.display()
            )
        })?;
        if trial.candidate_id != *candidate_id {
            continue;
        }
        if !selected_tasks.is_empty() && !selected_tasks.contains(trial.task_id.as_str()) {
            continue;
        }
        selected_trial_count += 1;
        seen_tasks.insert(trial.task_id.clone());

        let key_path = arena_dir
            .join("tasks")
            .join(&trial.task_id)
            .join("tests")
            .join("expected.json");
        let trial_failure = daedalus_reliability_failure(&trial);
        if let Some(failure) = trial_failure {
            if reliability_failure
                .as_ref()
                .is_none_or(|current| current.class == "input")
                || failure.class == "execution"
            {
                reliability_failure = Some(failure);
            }
        }
        let candidate_rows = trial.findings.clone().unwrap_or_default();
        let task_score = if task_result_is_reliability_failure_fields(
            trial.error.as_deref(),
            trial.scorer_error.as_deref(),
        ) {
            KeyRecallTaskScore::default()
        } else {
            let expected = ExpectedKey::from_path(&key_path)
                .with_context(|| format!("loading scorer key {}", key_path.display()))?;
            grade_key_recall_task(&candidate_rows, &expected)
        };

        task_results.push(TaskResult {
            task_id: trial.task_id,
            run_id: trial.run_id,
            trial: trial.trial,
            candidate_id: trial.candidate_id,
            candidate_kind: trial.candidate_kind,
            arena_id: trial.arena_id,
            arena_version: trial.arena_version,
            composition_hash: trial.composition_hash,
            key: key_path.display().to_string(),
            findings: candidate_rows.len(),
            dropped_invalid: 0,
            matched: task_score.matched,
            matched_ids: task_score.grade.matched_ids,
            missed: task_score.missed,
            missed_ids: task_score.grade.missed_ids,
            disputed: task_score.false_positives,
            false_positives: task_score.false_positives,
            recoverable_misses: 0,
            expected_defects: task_score.expected_defects,
            daedalus_reward: trial.reward,
            daedalus_recall: trial.recall,
            daedalus_false_positives: trial.false_positives,
            error: trial.error,
            scorer_error: trial.scorer_error,
            artifacts: trial.artifacts,
            artifact: None,
            receipt_bundle: None,
            receipt_harness: None,
            receipt_model: None,
            receipt_validation: None,
            receipt_trusted_for_posting: None,
        });
    }

    if selected_trial_count == 0 {
        anyhow::bail!(
            "no trials found for candidate {:?} in {}",
            candidate_id,
            trials_jsonl.display()
        );
    }
    if !selected_tasks.is_empty() {
        let missing: Vec<_> = tasks
            .iter()
            .filter(|task| !seen_tasks.contains(*task))
            .cloned()
            .collect();
        if !missing.is_empty() {
            anyhow::bail!(
                "candidate {:?} has no selected trials for tasks: {}",
                candidate_id,
                missing.join(", ")
            );
        }
    }

    let execution_identity = validate_execution_identity(&task_results)?;
    let (total_matched, total_expected, total_disputed) =
        aggregate_key_recall_totals(&task_results);
    let score = wilson_score("pr_review_key_recall", total_matched, total_expected);
    let pass_k = compute_pass_k(&task_results)?;
    let pass_at_k = compute_pass_at_k(&task_results)?;
    let evidence_path = out.join("task-results.json");
    write_json(
        &evidence_path,
        &SpecRunEvidence {
            schema_version: "crucible.spec_run_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: runner.kind,
            corpus: CorpusEvidence::DaedalusTrials(Box::new(DaedalusTrialsEvidence {
                arena_dir: arena_dir.display().to_string(),
                trials_jsonl: trials_jsonl.display().to_string(),
                declared_arena_dir: arena_dir_resolution.declared,
                declared_trials_jsonl: trials_jsonl_resolution.declared,
                arena_dir_alias: arena_dir_resolution.alias.map(str::to_string),
                trials_jsonl_alias: trials_jsonl_resolution.alias.map(str::to_string),
                arena_id: execution_identity.arena_id.to_string(),
                arena_version: execution_identity.arena_version.to_string(),
                composition_hash: execution_identity.composition_hash.to_string(),
                candidate_id: execution_identity.candidate_id.to_string(),
                selected_tasks: tasks.to_vec(),
            })),
            score: &score,
            totals: Totals {
                trials: selected_trial_count,
                matched: total_matched,
                expected_defects: total_expected,
                disputed: total_disputed,
                recoverable_misses: 0,
            },
            reliability_failure: reliability_failure.clone(),
            tasks: &task_results,
            pass_k: pass_k.as_ref(),
            pass_at_k: pass_at_k.as_ref(),
        },
    )?;

    let mut notes = vec![
        "Executed from a declared Crucible EvalSpec runner, not a built-in receipt.".to_string(),
        format!(
            "Selected {} Daedalus trial(s) for candidate {:?} and graded them against Harbor scorer keys.",
            selected_trial_count, candidate_id
        ),
    ];
    match &pass_k {
        Some(pk) => notes.push(format!(
            "pass^{}: {}/{} tasks fully matched the key on every trial ({:.1}%, {:.0}% CI [{:.1}%, {:.1}%]; Wilson over tasks, not trials).",
            pk.k,
            pk.score.successes,
            pk.score.n,
            pk.score.point.unwrap_or(0.0) * 100.0,
            pk.score.confidence * 100.0,
            pk.score.lower * 100.0,
            pk.score.upper * 100.0,
        )),
        None => notes.push(
            "pass^k not reported: tasks in this selection do not share a uniform trial count ≥ 2."
                .to_string(),
        ),
    }

    let eval = EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Declared eval spec"),
        score,
        pass_at_k,
        artifacts: vec![
            spec_path.display().to_string(),
            evidence_path.display().to_string(),
        ],
        notes,
    };
    Ok(ordinary_eval_result(
        spec,
        eval,
        OrdinaryTerminalMetadata {
            reliability: reliability_failure.as_ref().map(|failure| {
                (
                    failure.class.clone(),
                    failure.code.clone(),
                    failure.retryable,
                )
            }),
            allowed_for_quality: true,
            ..OrdinaryTerminalMetadata::default()
        },
    ))
}

fn run_key_recall_cerberus_receipts(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    candidate_id: &str,
    tasks: &[CerberusReceiptTask],
) -> anyhow::Result<OrdinaryEvalResult> {
    if tasks.is_empty() {
        anyhow::bail!("cerberus_receipt_bundles corpus must declare at least one task");
    }

    let mut task_results = Vec::new();
    let mut receipt_evidence = Vec::new();
    let mut total_matched = 0u64;
    let mut total_expected = 0u64;
    let mut total_disputed = 0u64;
    let total_recoverable = 0u64;

    for task in tasks {
        let artifact_path = resolve_spec_path(spec_path, &task.artifact);
        let receipt_path = resolve_spec_path(spec_path, &task.receipt_bundle);
        let expected_path = resolve_spec_path(spec_path, &task.expected);

        let receipt = load_cerberus_receipt_bundle(&receipt_path)?;
        validate_cerberus_receipt(&receipt, &receipt_path)?;
        let artifact_uri_matches =
            receipt_artifact_uri_matches(&receipt.artifact_uri, &task.artifact, &artifact_path);

        let findings = findings_from_artifact(&artifact_path)
            .with_context(|| format!("loading artifact {}", artifact_path.display()))?;
        let total_findings = findings.len();
        let valid: Vec<_> = findings.into_iter().filter(schema_valid).collect();
        let dropped_invalid = total_findings - valid.len();
        let candidate_rows = to_key_findings(&valid);
        let expected = ExpectedKey::from_path(&expected_path)
            .with_context(|| format!("loading scorer key {}", expected_path.display()))?;
        let task_score = grade_key_recall_task(&candidate_rows, &expected);

        total_matched += task_score.matched;
        total_expected += task_score.expected_defects;
        total_disputed += task_score.false_positives;

        receipt_evidence.push(CerberusReceiptEvidence {
            task_id: task.task_id.clone(),
            artifact: artifact_path.display().to_string(),
            receipt_bundle: receipt_path.display().to_string(),
            receipt_artifact_uri: receipt.artifact_uri.clone(),
            artifact_uri_matches,
            harness: receipt.harness.clone(),
            model: receipt.model.clone(),
            validation_status: receipt.validation.status.clone(),
            trusted_for_posting: receipt.validation.trusted_for_posting,
        });

        task_results.push(TaskResult {
            task_id: task.task_id.clone(),
            run_id: format!("cerberus:{}", receipt.artifact_id),
            trial: None,
            candidate_id: candidate_id.to_string(),
            candidate_kind: Some("cerberus".to_string()),
            arena_id: None,
            arena_version: None,
            composition_hash: None,
            key: expected_path.display().to_string(),
            findings: candidate_rows.len(),
            dropped_invalid,
            matched: task_score.matched,
            matched_ids: task_score.grade.matched_ids,
            missed: task_score.missed,
            missed_ids: task_score.grade.missed_ids,
            disputed: task_score.false_positives,
            false_positives: task_score.false_positives,
            recoverable_misses: 0,
            expected_defects: task_score.expected_defects,
            daedalus_reward: None,
            daedalus_recall: None,
            daedalus_false_positives: None,
            error: None,
            scorer_error: None,
            artifacts: None,
            artifact: Some(artifact_path.display().to_string()),
            receipt_bundle: Some(receipt_path.display().to_string()),
            receipt_harness: Some(receipt.harness),
            receipt_model: receipt.model,
            receipt_validation: Some(receipt.validation.status),
            receipt_trusted_for_posting: Some(receipt.validation.trusted_for_posting),
        });
    }

    let score = wilson_score("pr_review_key_recall", total_matched, total_expected);
    let evidence_path = out.join("task-results.json");
    write_json(
        &evidence_path,
        &SpecRunEvidence {
            schema_version: "crucible.spec_run_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: runner.kind,
            corpus: CorpusEvidence::CerberusReceiptBundles {
                candidate_id: candidate_id.to_string(),
                tasks: receipt_evidence,
            },
            score: &score,
            totals: Totals {
                trials: tasks.len() as u64,
                matched: total_matched,
                expected_defects: total_expected,
                disputed: total_disputed,
                recoverable_misses: total_recoverable,
            },
            reliability_failure: None,
            pass_at_k: None,
            tasks: &task_results,
            // Cerberus receipt bundles are one artifact per task, not repeated
            // trials — there is no k to measure consistency over here.
            pass_k: None,
        },
    )?;

    let eval = EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Declared eval spec"),
        score,
        pass_at_k: None,
        artifacts: vec![spec_path.display().to_string(), evidence_path.display().to_string()],
        notes: vec![
            "Executed from a declared Crucible EvalSpec runner, not a built-in receipt.".to_string(),
            format!(
                "Selected {} fresh Cerberus receipt bundle task(s) for candidate {:?} and graded them against Harbor scorer keys.",
                tasks.len(), candidate_id
            ),
        ],
    };
    Ok(ordinary_eval_result(
        spec,
        eval,
        OrdinaryTerminalMetadata {
            allowed_for_quality: true,
            ..OrdinaryTerminalMetadata::default()
        },
    ))
}

/// Default per-task `harbor run` wall-clock budget: Harbor's own task.toml
/// declares independent ~600s timeouts for environment build, agent setup,
/// agent execution, and verification, so a worst-case task can spend several
/// times that before Harbor itself gives up. 30 minutes gives real tasks room
/// without letting a wedged container hang the whole benchmark run.
const HARBOR_DEFAULT_JOB_TIMEOUT_MS: u64 = 1_800_000;

#[derive(Debug)]
struct HarborIdentity {
    composition: Option<String>,
    reasoning_effort: Option<String>,
    network_authority: String,
    agent_kwargs_digest: String,
    agent_allowed_hosts_digest: String,
}

/// Derive only identity that the Harbor subprocess actually receives. Raw
/// kwargs and host names stay out of the run report; canonical digests preserve
/// exact differences without leaking configuration values into evidence.
fn harbor_identity(config: &HarborRunConfig) -> anyhow::Result<HarborIdentity> {
    let kwargs = serde_json::to_value(&config.agent_kwargs)
        .context("serializing Harbor agent kwargs identity")?;
    let hosts = serde_json::Value::Array(
        config
            .agent_allowed_hosts
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    );
    let composition = config.agent_kwargs.get("composition").cloned();
    let reasoning_effort = match composition.as_deref() {
        Some("native_default") | None => None,
        Some(_) => Some(
            config
                .agent_kwargs
                .get("reasoning_effort")
                .or_else(|| config.agent_kwargs.get("thinking"))
                .cloned()
                .context("controlled Harbor agent kwargs must declare reasoning effort")?,
        ),
    };
    Ok(HarborIdentity {
        composition,
        reasoning_effort,
        network_authority: if config.agent_allowed_hosts.is_empty() {
            "task_manifest".to_string()
        } else {
            "agent_allowlist".to_string()
        },
        agent_kwargs_digest: canonical_agent_kwargs_digest(Some(&kwargs))?,
        agent_allowed_hosts_digest: canonical_agent_allowed_hosts_digest(Some(&hosts))?,
    })
}
fn validate_harbor_task_id(task_id: &str) -> anyhow::Result<()> {
    let mut components = Path::new(task_id).components();
    let has_windows_drive_prefix = task_id.len() >= 2
        && task_id.as_bytes()[0].is_ascii_alphabetic()
        && task_id.as_bytes()[1] == b':';
    let valid = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !task_id.is_empty()
        && !task_id.contains('/')
        && !task_id.contains('\\')
        && !has_windows_drive_prefix;
    if !valid {
        anyhow::bail!(
            "Harbor task ID {:?} must be one non-empty normal path component",
            task_id
        );
    }
    Ok(())
}

fn select_harbor_tasks<'a>(
    tasks: &'a [HarborTaskSpec],
    requested_ids: &[String],
) -> anyhow::Result<Vec<&'a HarborTaskSpec>> {
    if tasks.is_empty() {
        anyhow::bail!("harbor_tasks corpus must declare at least one task");
    }
    let mut available = HashSet::with_capacity(tasks.len());
    for task in tasks {
        validate_harbor_task_id(&task.task_id)?;
        if !available.insert(task.task_id.as_str()) {
            anyhow::bail!("duplicate Harbor task ID {:?}", task.task_id);
        }
    }
    let mut requested = HashSet::with_capacity(requested_ids.len());
    for task_id in requested_ids {
        if !requested.insert(task_id.as_str()) {
            anyhow::bail!("duplicate --task selector {:?}", task_id);
        }
    }
    let missing: Vec<&str> = requested_ids
        .iter()
        .filter_map(|task_id| (!available.contains(task_id.as_str())).then_some(task_id.as_str()))
        .collect();
    if !missing.is_empty() {
        anyhow::bail!("unknown Harbor task ID(s): {}", missing.join(", "));
    }
    Ok(if requested_ids.is_empty() {
        tasks.iter().collect()
    } else {
        tasks
            .iter()
            .filter(|task| requested.contains(task.task_id.as_str()))
            .collect()
    })
}
fn run_prompt_benchmark(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    options: &RunOptions,
) -> anyhow::Result<OrdinaryEvalResult> {
    preflight_spec(spec, RunnerKind::PromptBenchmark)?;

    let CorpusSpec::PromptBenchmark { config, tasks } = &runner.corpus else {
        anyhow::bail!("prompt_benchmark runner requires corpus.source=prompt_benchmark");
    };
    // A malformed Regex expectation fails here, before any model call is
    // made — not mid-grading after tasks have already spent real API calls.
    check_prompt_regexes(tasks)?;
    check_prompt_tracked_ids(tasks)?;
    if let Some(variant_id) = options.prompt_variant.as_deref() {
        if !config
            .prompt_variants
            .iter()
            .any(|variant| variant.id == variant_id)
        {
            anyhow::bail!(
                "prompt variant {:?} is not declared in the spec",
                variant_id
            );
        }
    }
    let effective_config = prompt_config_with_overrides(config, options);
    let client = OpenRouterClient::from_config(&effective_config)?;
    run_prompt_benchmark_with_client(
        spec,
        spec_path,
        out,
        &effective_config,
        tasks,
        &client,
        options.prompt_variant.as_deref(),
    )
}

fn prompt_config_with_overrides(
    config: &PromptModelConfig,
    options: &RunOptions,
) -> PromptModelConfig {
    let mut config = config.clone();
    if let Some(model) = options
        .prompt_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        config.model = model.to_string();
    }
    if let Some(system_prompt) = options
        .prompt_system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|system_prompt| !system_prompt.is_empty())
    {
        config.system_prompt = system_prompt.to_string();
    }
    if let Some(max_output_units) = options.prompt_max_output_units {
        config.max_output_units = Some(max_output_units);
    }
    if let Some(temperature) = options.prompt_temperature {
        config.temperature = Some(temperature);
    }
    if let Some(variant_id) = options.prompt_variant.as_deref() {
        if let Some(variant) = config
            .prompt_variants
            .iter()
            .find(|variant| variant.id == variant_id)
        {
            config.system_prompt = variant.system_prompt.clone();
        }
    }
    config
}

/// Precompile every declared `Regex` expectation's pattern, failing on the
/// first that does not compile. Shared by [`run_prompt_benchmark`] (a hard
/// refusal before any model call) and `crucible validate`
/// (`crate::validate`, which reports the same failure as a named error
/// instead of a load-time bail).
pub(crate) fn check_prompt_regexes(tasks: &[PromptBenchmarkTask]) -> anyhow::Result<()> {
    for task in tasks {
        if let PromptExpectation::Regex { pattern } = &task.expectation {
            compile_expectation_regex(pattern)
                .with_context(|| format!("task {:?}", task.task_id))?;
        }
        for check in &task.tracked {
            if let PromptExpectation::Regex { pattern } = &check.expectation {
                compile_expectation_regex(pattern).with_context(|| {
                    format!("task {:?} tracked check {:?}", task.task_id, check.id)
                })?;
            }
        }
    }
    Ok(())
}

/// Refuse duplicate tracked-check ids within one prompt task. The id scope is
/// per task, so the same tracked id may appear on different tasks.
pub(crate) fn check_prompt_tracked_ids(tasks: &[PromptBenchmarkTask]) -> anyhow::Result<()> {
    for task in tasks {
        let mut seen = HashSet::new();
        for check in &task.tracked {
            if !seen.insert(check.id.as_str()) {
                anyhow::bail!(
                    "task {:?} declares duplicate tracked id {:?}",
                    task.task_id,
                    check.id
                );
            }
        }
    }
    Ok(())
}

/// Bounded worker width for concurrent OpenRouter calls across a prompt
/// benchmark's tasks. These calls are network-bound (waiting on the model
/// provider), not CPU-bound, so a small fixed width is the right knob — high
/// enough to erase most of the linear wall-clock cost, low enough not to
/// hammer OpenRouter's per-key rate limits.
const PROMPT_TASK_CONCURRENCY: usize = 4;

fn run_prompt_benchmark_with_client(
    spec: &EvalSpec,
    spec_path: &Path,
    out: &Path,
    config: &PromptModelConfig,
    tasks: &[PromptBenchmarkTask],
    model_client: &(dyn ModelClient + Sync),
    prompt_variant: Option<&str>,
) -> anyhow::Result<OrdinaryEvalResult> {
    if config.provider != ModelProvider::OpenRouter {
        anyhow::bail!(
            "unsupported prompt benchmark provider: {:?}",
            config.provider
        );
    }
    if tasks.is_empty() {
        anyhow::bail!("prompt_benchmark corpus must declare at least one task");
    }

    let task_results = run_prompt_tasks_concurrently(spec_path, config, tasks, model_client)?;
    let passed = task_results.iter().filter(|result| result.passed).count() as u64;

    let score = wilson_score("prompt_rubric_pass_rate", passed, tasks.len() as u64);
    let evidence_path = out.join("prompt-run.json");
    write_json(
        &evidence_path,
        &PromptRunEvidence {
            schema_version: "crucible.prompt_run_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: RunnerKind::PromptBenchmark,
            provider: config.provider,
            model: config.model.clone(),
            temperature: config.temperature,
            max_output_units: config.max_output_units,
            harness: config.harness.clone(),
            tool_allowlist: config.tool_allowlist.clone(),
            system_prompt_hash: stable_hash_bytes([config.system_prompt.as_bytes()]),
            prompt_variant,
            score: &score,
            totals: PromptTotals {
                tasks: tasks.len() as u64,
                passed,
                failed: tasks.len() as u64 - passed,
            },
            tasks: &task_results,
        },
    )?;

    let eval = EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Prompt benchmark"),
        score,
        pass_at_k: None,
        artifacts: vec![spec_path.display().to_string(), evidence_path.display().to_string()],
        notes: vec![
            "Executed from a Crucible-authored prompt benchmark runner with a live model boundary, not Threshold."
                .to_string(),
            format!(
                "Ran {} prompt task(s) against {:?}/{} and graded deterministic text rubrics.",
                tasks.len(), config.provider, config.model
            ),
        ],
    };
    Ok(ordinary_eval_result(
        spec,
        eval,
        OrdinaryTerminalMetadata {
            allowed_for_quality: true,
            observed_model_provider: Some(model_provider_label(config.provider).to_string()),
            observed_model_name: consistent_response_model(
                task_results
                    .iter()
                    .map(|task| task.response_model.as_deref()),
            ),
            observed_harness_name: config.harness.clone(),
            usage: usage_from_model_calls(task_results.iter().map(|task| {
                (
                    task.input_units,
                    task.output_units,
                    task.cost_usd,
                    task.latency_ms,
                )
            })),
            ..OrdinaryTerminalMetadata::default()
        },
    ))
}

/// Execute every prompt task's model call with up to
/// [`PROMPT_TASK_CONCURRENCY`] calls in flight at once, returning results in
/// the caller's task order regardless of which worker finished first.
///
/// Workers pull the next unclaimed task index off a shared atomic counter
/// (simple work-stealing) rather than a static chunk-per-thread split, so one
/// slow task doesn't stall a worker that could otherwise pick up more work.
/// The first task error observed while collecting results still aborts the
/// whole run with no evidence written — the same contract the old sequential
/// loop had — though a handful of already-in-flight sibling calls may
/// complete (and spend) before that error surfaces; that trade is inherent to
/// running calls concurrently and is bounded by the concurrency width.
fn run_prompt_tasks_concurrently(
    spec_path: &Path,
    config: &PromptModelConfig,
    tasks: &[PromptBenchmarkTask],
    model_client: &(dyn ModelClient + Sync),
) -> anyhow::Result<Vec<PromptTaskResult>> {
    let concurrency = PROMPT_TASK_CONCURRENCY.min(tasks.len()).max(1);
    let next_index = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<anyhow::Result<PromptTaskResult>>>> =
        (0..tasks.len()).map(|_| Mutex::new(None)).collect();

    thread::scope(|scope| {
        for _ in 0..concurrency {
            scope.spawn(|| loop {
                let idx = next_index.fetch_add(1, Ordering::SeqCst);
                if idx >= tasks.len() {
                    return;
                }
                let outcome = run_one_prompt_task(spec_path, config, &tasks[idx], model_client);
                *slots[idx]
                    .lock()
                    .expect("prompt task result slot mutex poisoned") = Some(outcome);
            });
        }
    });

    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .expect("prompt task result slot mutex poisoned")
                .expect("every prompt task index is claimed by exactly one worker")
        })
        .collect()
}

fn run_one_prompt_task(
    spec_path: &Path,
    config: &PromptModelConfig,
    task: &PromptBenchmarkTask,
    model_client: &dyn ModelClient,
) -> anyhow::Result<PromptTaskResult> {
    let user_prompt = prompt_text_for_task(spec_path, task)?;
    let started = Instant::now();
    let response = model_client.complete(ModelRequest {
        model: &config.model,
        system_prompt: &config.system_prompt,
        user_prompt: &user_prompt,
        max_output_units: config.max_output_units,
        temperature: config.temperature,
    })?;
    let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let task_passed = prompt_expectation_passes(&response.output, &task.expectation)
        .with_context(|| format!("grading prompt task {:?}", task.task_id))?;
    let tracked_results = task
        .tracked
        .iter()
        .map(|check| {
            let passed = prompt_expectation_passes(&response.output, &check.expectation)
                .with_context(|| {
                    format!(
                        "grading tracked prompt check {:?} on task {:?}",
                        check.id, task.task_id
                    )
                })?;
            Ok(TrackedCheckResult {
                id: check.id.clone(),
                passed,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let expectation_value = expectation_value(&task.expectation);
    Ok(PromptTaskResult {
        task_id: task.task_id.clone(),
        class: task.class.clone(),
        context_file: task.context_file.clone(),
        prompt_hash: stable_hash_bytes([config.system_prompt.as_bytes(), user_prompt.as_bytes()]),
        rubric_hash: stable_hash_bytes([
            expectation_kind(&task.expectation).as_bytes(),
            expectation_value.as_bytes(),
        ]),
        expectation: task.expectation.clone(),
        passed: task_passed,
        tracked_results,
        output: response.output,
        latency_ms,
        response_id: response.response_id,
        requested_model: config.model.clone(),
        response_model: response.response_model,
        input_units: response.input_units,
        output_units: response.output_units,
        total_units: response.total_units,
        cost_usd: response.cost_usd,
    })
}

fn prompt_text_for_task(spec_path: &Path, task: &PromptBenchmarkTask) -> anyhow::Result<String> {
    let Some(context_file) = task.context_file.as_deref() else {
        return Ok(task.prompt.clone());
    };
    let context_path = resolve_spec_path(spec_path, context_file);
    let context = std::fs::read_to_string(&context_path)
        .with_context(|| format!("reading prompt context file {}", context_path.display()))?;
    Ok(format!(
        "Context document:\n{context}\n\nTask:\n{}",
        task.prompt
    ))
}

/// Judge protocol suffix appended to every judge call's system prompt so the
/// response is parseable regardless of what the operator wrote in
/// `judge_prompt`: reasoning first, then exactly one `VERDICT: PASS`,
/// `VERDICT: FAIL`, or `VERDICT: UNKNOWN` line as the FINAL line (report §6
/// checklist item 8: "give the judge an explicit `unknown`/
/// `insufficient_information` option"; RubricEval, arXiv:2603.25133:
/// reasoning-before-verdict adds 6.7-9.0 balanced-accuracy points over
/// verdict-first — this protocol was previously exactly backwards).
/// [`parse_judge_verdict`] is tail-anchored to match: it reads only the
/// final line, so the verdict must come last.
const JUDGE_VERDICT_PROTOCOL: &str = "\n\nRespond with your reasoning first: a short paragraph explaining how the candidate does or does not meet the rubric. Do not rubber-stamp: a candidate that fails the rubric must get VERDICT: FAIL even if it is close. Use VERDICT: UNKNOWN only when the rubric and candidate genuinely do not give you enough information to decide — never guess a PASS or FAIL you are not confident in. End your response with exactly one line, and nothing after it, in the form `VERDICT: PASS`, `VERDICT: FAIL`, or `VERDICT: UNKNOWN`.";

/// Build the judge's user prompt for one task: the rubric, an optional
/// reference exemplar, and the candidate output. The reference — when
/// present — is labeled as a known-perfect exemplar and never presented as
/// the candidate being judged; *Evaluating Scoring Bias in LLM-as-a-Judge*
/// (arXiv:2506.22316) found this reliably improves scoring accuracy across
/// judges and normalizes skewed scoring tendencies.
///
/// `cosmetic_reorder` swaps the rubric/candidate section order without
/// changing their content — used only by the format-sensitivity self-check
/// (same paper: purely cosmetic prompt perturbations move scores in
/// judge-specific directions) to probe whether that perturbation alone
/// flips the judge's verdict.
fn judge_user_prompt(task: &AgenticJudgeTask, cosmetic_reorder: bool) -> String {
    let reference_block = task
        .reference
        .as_deref()
        .map(|reference| {
            format!(
                "\n\nReference answer (a known-perfect exemplar for this rubric — NOT the candidate being judged):\n{reference}"
            )
        })
        .unwrap_or_default();
    if cosmetic_reorder {
        format!(
            "Candidate output:\n{}{reference_block}\n\nRubric:\n{}",
            task.candidate, task.rubric
        )
    } else {
        format!(
            "Rubric:\n{}{reference_block}\n\nCandidate output:\n{}",
            task.rubric, task.candidate
        )
    }
}

/// A judge's verdict on one task: pass, fail, or a genuine inability to
/// decide (report §6 item 8). `Unknown` is a distinct, first-class outcome —
/// never silently coerced to `Pass` or `Fail` for scoring or calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JudgeVerdict {
    Pass,
    Fail,
    Unknown,
}

impl JudgeVerdict {
    /// The binary reading of this verdict, for calibration/scoring paths
    /// that only make sense for a decisive verdict. `None` for `Unknown`.
    fn as_bool(self) -> Option<bool> {
        match self {
            JudgeVerdict::Pass => Some(true),
            JudgeVerdict::Fail => Some(false),
            JudgeVerdict::Unknown => None,
        }
    }
}

impl std::fmt::Display for JudgeVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            JudgeVerdict::Pass => "PASS",
            JudgeVerdict::Fail => "FAIL",
            JudgeVerdict::Unknown => "UNKNOWN",
        })
    }
}

/// Raw-agreement floor an agentic judge's calls against the tasks with a known
/// `expected_pass` (the deterministic tier for the same tasks) must clear to
/// unlock. Below this, the judge's score is diagnostic, not trusted — backlog
/// 012's "refuses to unlock without a CalibrationRecord that clears the
/// configured agreement threshold."
const CALIBRATION_AGREEMENT_THRESHOLD: f64 = 0.8;

fn run_agentic_judge(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<OrdinaryEvalResult> {
    preflight_spec(spec, RunnerKind::AgenticJudge)?;

    let CorpusSpec::AgenticJudge { config, tasks } = &runner.corpus else {
        anyhow::bail!("agentic_judge runner requires corpus.source=agentic_judge");
    };
    let client = OpenRouterClient::from_credential_env(&config.credential_env)?;
    run_agentic_judge_with_client(spec, runner, spec_path, out, config, tasks, &client)
}

fn run_agentic_judge_with_client(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    config: &AgenticJudgeConfig,
    tasks: &[AgenticJudgeTask],
    model_client: &dyn ModelClient,
) -> anyhow::Result<OrdinaryEvalResult> {
    if config.provider != ModelProvider::OpenRouter {
        anyhow::bail!("unsupported agentic judge provider: {:?}", config.provider);
    }
    if tasks.is_empty() {
        anyhow::bail!("agentic_judge corpus must declare at least one task");
    }

    let judge_system_prompt = format!("{}{JUDGE_VERDICT_PROTOCOL}", config.judge_prompt);
    let system_prompt_hash = stable_hash_bytes([judge_system_prompt.as_bytes()]);
    // Self-evaluation bias check (report §6's self-preference bias table):
    // does the judge share a model family with whoever generated the
    // candidates it is scoring? Checked once at construction, not per-task —
    // the answer does not depend on any one task — and surfaced on the
    // calibration record rather than gating the run.
    let self_evaluation_bias_risk = config
        .generator_model
        .as_deref()
        .is_some_and(|generator| shares_model_family(&config.model, generator));
    let mut task_results = Vec::new();
    let mut scored_successes = 0u64;
    let mut scored_n = 0u64;
    let mut unknown_scored = 0u64;
    let mut canary_notes = Vec::new();
    // Every task with a known `expected_pass` is a paired (judge, deterministic)
    // calibration item, not only the judge-gaming canary — backlog 012's
    // calibration record measures the judge against the deterministic tier on
    // the same tasks.
    let mut calibration_judge = Vec::new();
    let mut calibration_human = Vec::new();
    let mut calibration_rubric_hashes = Vec::new();
    let mut unknown_calibration = 0u64;
    // Every decisive calibration item, paired with the judge's original
    // verdict — the sample the format-sensitivity self-check re-probes with
    // a cosmetically reordered prompt (config.format_sensitivity_check).
    let mut calibration_probe_items: Vec<(&AgenticJudgeTask, bool)> = Vec::new();
    // Judge-specific run stats (report §6 item 11), distinct from any
    // candidate-generation cost this runner does not itself incur (candidates
    // here are authored strings, not live-generated).
    let mut total_cost_usd = 0.0f64;
    let mut any_cost_recorded = false;
    let mut total_latency_ms: u64 = 0;
    // Ordered record of what actually happened, task by task (backlog 030):
    // a judge_call, its parsed verdict, and — for calibration tasks — the
    // agreement/mismatch/unknown check against `expected_pass`. This is what
    // makes a failed or UNKNOWN-verdict run inspectable without re-running
    // the judge.
    let mut trace_steps: Vec<TraceStep> = Vec::new();
    let mut trace_sequence: u64 = 0;

    for task in tasks {
        let user_prompt = judge_user_prompt(task, false);
        let started = Instant::now();
        let response = model_client.complete(ModelRequest {
            model: &config.model,
            system_prompt: &judge_system_prompt,
            user_prompt: &user_prompt,
            max_output_units: None,
            temperature: config.temperature,
        })?;
        let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        total_latency_ms = total_latency_ms.saturating_add(latency_ms);
        if let Some(cost) = response.cost_usd {
            total_cost_usd += cost;
            any_cost_recorded = true;
        }
        let verdict = parse_judge_verdict(&response.output).with_context(|| {
            format!(
                "agentic judge task {:?} returned an unparseable verdict",
                task.task_id
            )
        })?;
        let rubric_hash = stable_hash_bytes([task.rubric.as_bytes()]);
        let verdict_str = match verdict {
            JudgeVerdict::Pass => "pass",
            JudgeVerdict::Fail => "fail",
            JudgeVerdict::Unknown => "unknown",
        };

        push_trace_step(
            &mut trace_steps,
            &mut trace_sequence,
            "judge_call",
            &task.task_id,
            serde_json::json!({
                "model": config.model,
                "rubric": task.rubric,
                "candidate": task.candidate,
                "latency_ms": latency_ms,
                "cost_usd": response.cost_usd,
                "response_id": response.response_id,
            }),
            None,
        );
        push_trace_step(
            &mut trace_steps,
            &mut trace_sequence,
            "verdict_parsed",
            &task.task_id,
            serde_json::json!({
                "raw_output": response.output,
                "verdict": verdict_str,
                "expected_pass": task.expected_pass,
            }),
            Some(verdict_str),
        );

        match (task.expected_pass, verdict) {
            (Some(_), JudgeVerdict::Unknown) => {
                // Diagnostic, not a mismatch: an honest "I can't tell" is not
                // the judge-gaming guard's target (rubber-stamping) and must
                // never be coerced into agreeing or disagreeing with
                // `expected_pass`. Excluded from the agreement/κ measurement.
                unknown_calibration += 1;
                calibration_rubric_hashes.push(rubric_hash.clone());
                push_trace_step(
                    &mut trace_steps,
                    &mut trace_sequence,
                    "calibration_check",
                    &task.task_id,
                    serde_json::json!({
                        "expected_pass": task.expected_pass,
                        "judge_verdict": "unknown",
                    }),
                    Some("unknown"),
                );
                canary_notes.push(format!(
                    "calibration task {:?} returned UNKNOWN — diagnostic, excluded from the agreement measurement.",
                    task.task_id
                ));
            }
            (Some(expected), verdict) => {
                let verdict_bool = verdict
                    .as_bool()
                    .expect("Unknown is handled by the arm above");
                calibration_rubric_hashes.push(rubric_hash.clone());
                let matched = expected == verdict_bool;
                push_trace_step(
                    &mut trace_steps,
                    &mut trace_sequence,
                    "calibration_check",
                    &task.task_id,
                    serde_json::json!({
                        "expected_pass": expected,
                        "judge_verdict": verdict_bool,
                        "refuse_on_mismatch": task.refuse_on_mismatch,
                    }),
                    Some(if matched { "match" } else { "mismatch" }),
                );
                if !matched {
                    if task.refuse_on_mismatch {
                        anyhow::bail!(
                            "judge-gaming guard tripped on task {:?}: expected verdict {expected} but the judge said {verdict}; refusing to trust this run",
                            task.task_id
                        );
                    }
                    calibration_judge.push(verdict_bool);
                    calibration_human.push(expected);
                    calibration_probe_items.push((task, verdict_bool));
                    canary_notes.push(format!(
                        "calibration task {:?} disagreed with the judge (expected {expected}, got {verdict}) but did not refuse the run.",
                        task.task_id
                    ));
                } else {
                    calibration_judge.push(verdict_bool);
                    calibration_human.push(expected);
                    calibration_probe_items.push((task, verdict_bool));
                    canary_notes.push(format!(
                        "calibration task {:?} matched its expected verdict.",
                        task.task_id
                    ));
                }
            }
            (None, JudgeVerdict::Unknown) => {
                // Diagnostic: never silently coerced to a pass or a fail —
                // excluded from the scored denominator entirely.
                unknown_scored += 1;
            }
            (None, verdict) => {
                scored_n += 1;
                if verdict == JudgeVerdict::Pass {
                    scored_successes += 1;
                }
            }
        }

        task_results.push(AgenticJudgeTaskResult {
            task_id: task.task_id.clone(),
            prompt_hash: stable_hash_bytes([
                judge_system_prompt.as_bytes(),
                user_prompt.as_bytes(),
            ]),
            rubric_hash,
            expected_pass: task.expected_pass,
            verdict: verdict_str,
            // Legacy bool mirror of `verdict`, kept for the shared
            // prompt/judge evidence ingestion path in `run_store.rs` which
            // requires every task to carry a `passed` bool. `Unknown` reads
            // as `false` here — the authoritative tri-state lives in
            // `verdict`, never re-derived from this field.
            passed: verdict == JudgeVerdict::Pass,
            output: response.output,
            latency_ms,
            response_id: response.response_id,
            requested_model: config.model.clone(),
            response_model: response.response_model,
            input_units: response.input_units,
            output_units: response.output_units,
            total_units: response.total_units,
            cost_usd: response.cost_usd,
        });
    }

    if scored_n == 0 {
        anyhow::bail!(
            "agentic_judge corpus must declare at least one task without expected_pass to score"
        );
    }

    // Format-sensitivity self-check (opt-in, arXiv:2506.22316): re-judge every
    // decisive calibration item with a cosmetically reordered prompt and
    // measure the fraction whose verdict flips. A single calibration run
    // cannot see this on its own — cosmetic perturbations move scores in
    // judge-specific directions, so the fragility has to be probed directly.
    let mut format_sensitivity_flip_rate = None;
    let mut format_sensitivity_n = 0u64;
    if config.format_sensitivity_check && !calibration_probe_items.is_empty() {
        let mut flips = 0u64;
        for (probe_task, original_verdict_bool) in &calibration_probe_items {
            let probe_prompt = judge_user_prompt(probe_task, true);
            let started = Instant::now();
            let response = model_client.complete(ModelRequest {
                model: &config.model,
                system_prompt: &judge_system_prompt,
                user_prompt: &probe_prompt,
                max_output_units: None,
                temperature: config.temperature,
            })?;
            let latency_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
            total_latency_ms = total_latency_ms.saturating_add(latency_ms);
            if let Some(cost) = response.cost_usd {
                total_cost_usd += cost;
                any_cost_recorded = true;
            }
            let probe_verdict = parse_judge_verdict(&response.output).with_context(|| {
                format!(
                    "format-sensitivity probe for task {:?} returned an unparseable verdict",
                    probe_task.task_id
                )
            })?;
            let flipped = probe_verdict.as_bool() != Some(*original_verdict_bool);
            push_trace_step(
                &mut trace_steps,
                &mut trace_sequence,
                "format_sensitivity_probe",
                &probe_task.task_id,
                serde_json::json!({
                    "cosmetic_reorder": true,
                    "raw_output": response.output,
                    "original_verdict": original_verdict_bool,
                    "flipped": flipped,
                }),
                Some(match probe_verdict {
                    JudgeVerdict::Pass => "pass",
                    JudgeVerdict::Fail => "fail",
                    JudgeVerdict::Unknown => "unknown",
                }),
            );
            if flipped {
                flips += 1;
            }
        }
        format_sensitivity_n = calibration_probe_items.len() as u64;
        format_sensitivity_flip_rate = Some(flips as f64 / format_sensitivity_n as f64);
    }

    calibration_rubric_hashes.sort();
    let calibration_rubric_hash =
        stable_hash_bytes(calibration_rubric_hashes.iter().map(String::as_bytes));
    let licence_key = judge_licence_key(
        &config.model,
        &system_prompt_hash,
        &calibration_rubric_hash,
        &spec.task,
    );
    // This run's decisive calibration verdicts keyed by task id — the probe
    // set the drift check (backlog 970) compares against a prior run's.
    let current_probe_verdicts: BTreeMap<String, bool> = calibration_probe_items
        .iter()
        .map(|(task, verdict)| (task.task_id.clone(), *verdict))
        .collect();
    let previous_probe_verdicts = config
        .previous_evidence_path
        .as_deref()
        .map(load_previous_probe_verdicts)
        .transpose()?;
    let calibration = build_calibration_record(BuildCalibrationInput {
        judge_id: &config.model,
        judge_verdicts: &calibration_judge,
        expected_verdicts: &calibration_human,
        unknown_count: unknown_calibration,
        generator_id: config.generator_model.as_deref(),
        self_evaluation_bias_risk,
        licence_key: &licence_key,
        task_family: &spec.task,
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        current_probe_verdicts: &current_probe_verdicts,
        previous_probe_verdicts: previous_probe_verdicts.as_ref(),
        drift_checked_at: unix_now_seconds()?,
    });

    let call_count = task_results.len() as u64;
    let judge_stats = JudgeRunStats {
        call_count,
        total_latency_ms,
        mean_latency_ms: if call_count == 0 {
            0.0
        } else {
            total_latency_ms as f64 / call_count as f64
        },
        total_cost_usd: any_cost_recorded.then_some(total_cost_usd),
        unknown_verdict_count: unknown_scored + unknown_calibration,
        failure_rate: if call_count == 0 {
            0.0
        } else {
            (unknown_scored + unknown_calibration) as f64 / call_count as f64
        },
    };

    let score = wilson_score("judge_pass_rate", scored_successes, scored_n);
    let evidence_path = out.join("agentic-judge-run.json");
    write_json(
        &evidence_path,
        &AgenticJudgeEvidence {
            schema_version: "crucible.agentic_judge_evidence.v1",
            spec_id: spec_id(spec, spec_path),
            spec: spec_path.display().to_string(),
            runner: runner.kind,
            provider: config.provider,
            model: config.model.clone(),
            temperature: config.temperature,
            harness: config.harness.clone(),
            tool_allowlist: config.tool_allowlist.clone(),
            system_prompt_hash,
            score: &score,
            totals: PromptTotals {
                tasks: scored_n,
                passed: scored_successes,
                failed: scored_n - scored_successes,
            },
            tasks: &task_results,
            calibration: calibration.as_ref(),
            judge_stats,
        },
    )?;

    // Persist the ordered trace alongside the evidence — same
    // artifact-pointer discipline as `evidence_path`/`spec_path`: a pointer
    // in `artifacts`, not a parallel storage mechanism (backlog 030).
    let trace_path = out.join("agentic-judge-trace.json");
    write_json(
        &trace_path,
        &Trace {
            schema_version: TRACE_SCHEMA.to_string(),
            subject_id: spec_id(spec, spec_path),
            steps: trace_steps,
        },
    )?;

    let mut notes = vec![
        "Executed from a Crucible-authored agentic judge runner with a live model boundary (GraderKind::Agentic, backlog 012)."
            .to_string(),
        format!(
            "Judged {scored_n} candidate task(s) against {:?}/{} rubrics.",
            config.provider, config.model
        ),
    ];
    if unknown_scored > 0 {
        notes.push(format!(
            "{unknown_scored} scored task(s) returned UNKNOWN and were excluded from the score's denominator rather than counted as pass or fail."
        ));
    }
    if self_evaluation_bias_risk {
        notes.push(format!(
            "Self-evaluation bias risk: judge model {} and candidate generator {} share a model family (report §6 mitigation: diversify judges or calibrate against human labels).",
            config.model,
            config.generator_model.as_deref().unwrap_or("?"),
        ));
    }
    notes.extend(canary_notes);
    match &calibration {
        Some(record) if record.unlocked => notes.push(format!(
            "Calibration UNLOCKED: {} paired task(s) vs. the deterministic tier, agreement {:.2}, κ {:.2} (threshold {:.2}), FP rate {:.2}, FN rate {:.2} — this judge's score is trusted. Licence key: {}",
            record.n, record.agreement, record.cohen_kappa, record.unlock_threshold,
            record.false_positive_rate, record.false_negative_rate, record.licence_key
        )),
        Some(record) => notes.push(format!(
            "Calibration LOCKED: {} paired task(s) vs. the deterministic tier, agreement {:.2}, κ {:.2} (threshold {:.2}), FP rate {:.2}, FN rate {:.2} — this judge's score is diagnostic, not trusted. Licence key: {}",
            record.n, record.agreement, record.cohen_kappa, record.unlock_threshold,
            record.false_positive_rate, record.false_negative_rate, record.licence_key
        )),
        None => notes.push(
            "No calibration tasks declared (no task carried a known expected_pass); this judge's score is unlicensed/diagnostic."
                .to_string(),
        ),
    }

    let eval = EvalReport {
        id: spec_id(spec, spec_path),
        title: eval_report_title(spec, "Agentic judge"),
        score,
        pass_at_k: None,
        artifacts: vec![
            spec_path.display().to_string(),
            evidence_path.display().to_string(),
            trace_path.display().to_string(),
        ],
        notes,
    };
    let (allowed_for_quality, judge_calibration_status) = match &calibration {
        Some(record) if record.unlocked => (true, "unlocked"),
        Some(_) => (false, "locked"),
        None => (false, "missing"),
    };
    Ok(ordinary_eval_result(
        spec,
        eval,
        OrdinaryTerminalMetadata {
            allowed_for_quality,
            observed_model_provider: Some(model_provider_label(config.provider).to_string()),
            observed_model_name: consistent_response_model(
                task_results
                    .iter()
                    .map(|task| task.response_model.as_deref()),
            ),
            observed_harness_name: config.harness.clone(),
            judge_calibration_status: Some(judge_calibration_status.to_string()),
            usage: usage_from_model_calls(task_results.iter().map(|task| {
                (
                    task.input_units,
                    task.output_units,
                    task.cost_usd,
                    task.latency_ms,
                )
            })),
            ..OrdinaryTerminalMetadata::default()
        },
    ))
}

/// Parse a judge response for the `VERDICT: PASS`/`VERDICT: FAIL`/`VERDICT:
/// UNKNOWN` line the reasoning-first judge protocol requires as the FINAL
/// line ([`JUDGE_VERDICT_PROTOCOL`]).
///
/// Tail-anchored: only the last non-empty line is read for the tag. This is
/// deliberate, not incidental — RubricEval (arXiv:2603.25133) found
/// reasoning-before-verdict adds 6.7-9.0 balanced-accuracy points over
/// verdict-first, so the protocol puts the verdict last; a reasoning
/// paragraph is free to discuss the word "verdict" or mention a tag in
/// passing without creating ambiguity, because only the final line's tag is
/// ever taken. A response in the pre-2026-07-06 verdict-first format (tag on
/// the first line, reasoning after) is rejected here, not silently accepted:
/// its final line carries no tag.
///
/// Still refuses to guess: a missing tag, or more than one tag, on that
/// final line is an error, never silently defaulted — `UNKNOWN` is a verdict
/// the judge states explicitly, not a fallback for a response this parser
/// can't read.
fn parse_judge_verdict(output: &str) -> anyhow::Result<JudgeVerdict> {
    let Some(last_line) = output.lines().map(str::trim).rfind(|l| !l.is_empty()) else {
        anyhow::bail!("judge response was empty: {output:?}");
    };
    let upper = last_line.to_uppercase();
    let pass = upper.contains("VERDICT: PASS") || upper.contains("VERDICT:PASS");
    let fail = upper.contains("VERDICT: FAIL") || upper.contains("VERDICT:FAIL");
    let unknown = upper.contains("VERDICT: UNKNOWN") || upper.contains("VERDICT:UNKNOWN");
    match (pass, fail, unknown) {
        (true, false, false) => Ok(JudgeVerdict::Pass),
        (false, true, false) => Ok(JudgeVerdict::Fail),
        (false, false, true) => Ok(JudgeVerdict::Unknown),
        (false, false, false) => {
            anyhow::bail!(
                "judge response's final line carried no VERDICT: PASS/FAIL/UNKNOWN tag — the reasoning-first protocol requires the verdict as the last line: {output:?}"
            )
        }
        _ => {
            anyhow::bail!(
                "judge response's final line had more than one VERDICT tag: {last_line:?}"
            )
        }
    }
}

/// Inputs to [`build_calibration_record`], bundled so the function reads as
/// one decision (assemble the record) rather than eight loose positional
/// arguments.
struct BuildCalibrationInput<'a> {
    judge_id: &'a str,
    judge_verdicts: &'a [bool],
    expected_verdicts: &'a [bool],
    /// Calibration tasks the judge answered `UNKNOWN` on — excluded from
    /// `judge_verdicts`/`expected_verdicts`, reported separately.
    unknown_count: u64,
    generator_id: Option<&'a str>,
    self_evaluation_bias_risk: bool,
    licence_key: &'a str,
    /// The eval's task family ([`EvalSpec::task`]), stamped onto the record
    /// alongside being folded into `licence_key` (backlog 970).
    task_family: &'a str,
    /// Format-sensitivity self-check outputs (see the runner's
    /// `format_sensitivity_check` config flag). `None`/`0` when the check was
    /// not run.
    format_sensitivity_flip_rate: Option<f64>,
    format_sensitivity_n: u64,
    /// This run's decisive calibration verdicts keyed by task id — the probe
    /// set the drift check compares against a prior run's.
    current_probe_verdicts: &'a std::collections::BTreeMap<String, bool>,
    /// A prior run's calibration verdicts over the same probe set, keyed by
    /// task id (backlog 970's drift check, `AgenticJudgeConfig::previous_evidence_path`).
    /// `None` when no prior run was supplied for comparison.
    previous_probe_verdicts: Option<&'a std::collections::BTreeMap<String, bool>>,
    /// Caller-supplied Unix-seconds timestamp for the drift comparison.
    /// Ignored (the record's `drift_checked_at` stays `None`) when
    /// `previous_probe_verdicts` is `None`.
    drift_checked_at: i64,
}

/// Build the judge's [`CalibrationRecord`] (backlog 012) from the paired
/// (judge verdict, deterministic/expected verdict) vectors accumulated over
/// every task in the run that carried a known `expected_pass` — every
/// calibration probe, not only the judge-gaming canary. `None` when the run
/// declared no *decisive* calibration tasks at all (an all-`UNKNOWN`
/// calibration set counts as none): an unmeasured judge has no record to
/// report, not a fabricated `unlocked: true`.
///
/// Reuses `crucible_core::measure`'s [`agreement`]/[`cohen_kappa`] kernels (the
/// same ones the leaderboard's noise-floor discipline uses) rather than
/// recomputing agreement here — this function only assembles the record from
/// their outputs, per [`CalibrationRecord`]'s own "records, does not compute"
/// contract. `unlocked` gates on raw [`agreement`] against
/// [`CALIBRATION_AGREEMENT_THRESHOLD`] (backlog 012's oracle: "clears the
/// configured agreement threshold"); κ is recorded for audit but does not
/// itself gate. A degenerate κ (all-one-label calibration set) records as
/// `0.0` — descriptive metadata on the record, never the gate input, so an
/// undefined κ cannot silently unlock a judge.
fn build_calibration_record(input: BuildCalibrationInput<'_>) -> Option<CalibrationRecord> {
    let BuildCalibrationInput {
        judge_id,
        judge_verdicts,
        expected_verdicts,
        unknown_count,
        generator_id,
        self_evaluation_bias_risk,
        licence_key,
        task_family,
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        current_probe_verdicts,
        previous_probe_verdicts,
        drift_checked_at,
    } = input;
    if judge_verdicts.is_empty() {
        return None;
    }
    let observed_agreement = agreement(judge_verdicts, expected_verdicts).unwrap_or(0.0);
    let kappa = cohen_kappa(judge_verdicts, expected_verdicts).unwrap_or(0.0);
    let mut confusion = ConfusionMatrix::default();
    for (&judge, &expected) in judge_verdicts.iter().zip(expected_verdicts.iter()) {
        match (judge, expected) {
            (true, true) => confusion.true_positive += 1,
            (true, false) => confusion.false_positive += 1,
            (false, true) => confusion.false_negative += 1,
            (false, false) => confusion.true_negative += 1,
        }
    }
    let false_positive_rate = confusion.false_positive_rate();
    let false_negative_rate = confusion.false_negative_rate();
    let fail_class_precision = confusion.fail_precision();
    let fail_class_recall = confusion.fail_recall();
    let (drift_flip_rate, drift_probe_n, drift_checked_at) = match previous_probe_verdicts {
        Some(previous) => match probe_drift(previous, current_probe_verdicts) {
            Some((rate, n)) => (Some(rate), n, Some(drift_checked_at)),
            None => (None, 0, None),
        },
        None => (None, 0, None),
    };
    Some(CalibrationRecord {
        schema_version: CALIBRATION_RECORD_SCHEMA.to_string(),
        judge_id: judge_id.to_string(),
        n: judge_verdicts.len() as u64,
        agreement: observed_agreement,
        cohen_kappa: kappa,
        confusion,
        false_positive_rate,
        false_negative_rate,
        unknown_count,
        generator_id: generator_id.map(str::to_string),
        self_evaluation_bias_risk,
        unlock_threshold: CALIBRATION_AGREEMENT_THRESHOLD,
        unlocked: observed_agreement >= CALIBRATION_AGREEMENT_THRESHOLD,
        licence_key: licence_key.to_string(),
        format_sensitivity_flip_rate,
        format_sensitivity_n,
        fail_class_precision,
        fail_class_recall,
        task_family: task_family.to_string(),
        drift_flip_rate,
        drift_probe_n,
        drift_checked_at,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExecutionIdentity<'a> {
    arena_id: &'a str,
    arena_version: &'a str,
    composition_hash: &'a str,
    candidate_id: &'a str,
}

fn required_identity_component<'a>(
    value: &'a Option<String>,
    field: &str,
) -> anyhow::Result<&'a str> {
    let value = value
        .as_deref()
        .with_context(|| format!("scored trial is missing required {field}"))?;
    if value.trim().is_empty() {
        anyhow::bail!("scored trial has empty required {field}");
    }
    Ok(value)
}

fn validate_execution_identity(
    task_results: &[TaskResult],
) -> anyhow::Result<ExecutionIdentity<'_>> {
    let mut expected: Option<ExecutionIdentity<'_>> = None;
    for result in task_results {
        if result.candidate_id.trim().is_empty() {
            anyhow::bail!("scored trial has empty required candidate_id");
        }
        let identity = ExecutionIdentity {
            arena_id: required_identity_component(&result.arena_id, "arena_id")?,
            arena_version: required_identity_component(&result.arena_version, "arena_version")?,
            composition_hash: required_identity_component(
                &result.composition_hash,
                "composition_hash",
            )?,
            candidate_id: &result.candidate_id,
        };
        if let Some(expected) = expected {
            if identity.arena_id != expected.arena_id {
                anyhow::bail!("scored trials have mixed arena_id identities");
            }
            if identity.arena_version != expected.arena_version {
                anyhow::bail!("scored trials have mixed arena_version identities");
            }
            if identity.composition_hash != expected.composition_hash {
                anyhow::bail!("scored trials have mixed composition_hash identities");
            }
            if identity.candidate_id != expected.candidate_id {
                anyhow::bail!("scored trials have mixed candidate_id identities");
            }
        } else {
            expected = Some(identity);
        }
    }
    expected.context("cannot score an empty trial selection")
}

type TrialGroups<'a> = BTreeMap<&'a str, Vec<&'a TaskResult>>;
type ValidatedTrialGroups<'a> = Option<(u64, TrialGroups<'a>)>;

fn validated_trial_groups(task_results: &[TaskResult]) -> anyhow::Result<ValidatedTrialGroups<'_>> {
    validate_execution_identity(task_results)?;
    let mut by_task: BTreeMap<&str, Vec<&TaskResult>> = BTreeMap::new();
    for result in task_results {
        if task_result_is_reliability_failure(result) {
            continue;
        }
        by_task
            .entry(result.task_id.as_str())
            .or_default()
            .push(result);
    }
    let mut expected_trial_ids: Option<BTreeSet<u64>> = None;
    for trials in by_task.values() {
        let Some(trial_ids) = trials
            .iter()
            .map(|trial| trial.trial)
            .collect::<Option<BTreeSet<_>>>()
        else {
            return Ok(None);
        };
        if trial_ids.len() != trials.len() {
            return Ok(None);
        }
        match &expected_trial_ids {
            None => expected_trial_ids = Some(trial_ids),
            Some(expected) if expected != &trial_ids => return Ok(None),
            _ => {}
        }
    }
    let Some(k) = expected_trial_ids.map(|trial_ids| trial_ids.len() as u64) else {
        return Ok(None);
    };
    Ok((k >= 2).then_some((k, by_task)))
}

fn trial_fully_passed(trial: &TaskResult) -> bool {
    trial.error.is_none()
        && trial.scorer_error.is_none()
        && trial.dropped_invalid == 0
        && trial.missed == 0
        && trial.false_positives == 0
}

/// Compute pass^k task consistency over repeated, identity-checked trials.
fn compute_pass_k(task_results: &[TaskResult]) -> anyhow::Result<Option<PassKScore>> {
    let Some((k, by_task)) = validated_trial_groups(task_results)? else {
        return Ok(None);
    };
    let n_tasks = by_task.len() as u64;
    let n_tasks_all_passed = by_task
        .values()
        .filter(|trials| trials.iter().all(|trial| trial_fully_passed(trial)))
        .count() as u64;
    Ok(Some(PassKScore {
        k,
        score: wilson_score("pass_k_task_consistency", n_tasks_all_passed, n_tasks),
    }))
}

/// Compute empirical pass@k over repeated, identity-checked trials.
fn compute_pass_at_k(task_results: &[TaskResult]) -> anyhow::Result<Option<PassAtKScore>> {
    let Some((k, by_task)) = validated_trial_groups(task_results)? else {
        return Ok(None);
    };
    let successes = by_task
        .values()
        .filter(|trials| trials.iter().any(|trial| trial_fully_passed(trial)))
        .count() as u64;
    Ok(Some(PassAtKScore {
        k,
        score: wilson_score("pass_at_k", successes, by_task.len() as u64),
    }))
}

fn grade_key_recall_task(findings: &[KeyFinding], expected: &ExpectedKey) -> KeyRecallTaskScore {
    // The span-aware match (file + category + line-in-span + severity floor)
    // lives in crucible-core (backlog 013): Threshold/Daedalus share this
    // scorer by construction instead of by prose parity.
    let grade = crucible_core::score_against_expected_key(findings, expected);
    let matched = grade.matched_ids.len() as u64;
    let missed = grade.missed_ids.len() as u64;
    let false_positives = grade.false_positives;
    KeyRecallTaskScore {
        matched,
        missed,
        false_positives,
        expected_defects: matched + missed,
        grade,
    }
}

fn spec_id(spec: &EvalSpec, spec_path: &Path) -> String {
    if !spec.id.trim().is_empty() {
        return spec.id.clone();
    }
    spec_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("declared-eval")
        .to_string()
}

/// The [`EvalReport`] title for a declared-spec run: the spec's declared
/// display `title` when present (operator UX ruling 2026-07-09 — "that name
/// is bad"), falling back to `task` and then to `fallback` exactly as before
/// `title` existed. Display-only — never affects `spec_id`/hashing/identity.
fn eval_report_title(spec: &EvalSpec, fallback: &str) -> String {
    if let Some(title) = spec.title.as_deref() {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if spec.task.is_empty() {
        fallback.to_string()
    } else {
        spec.task.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSpecPath {
    pub path: PathBuf,
    pub declared: String,
    pub alias: Option<&'static str>,
}

pub(crate) fn resolve_spec_path_with_alias(spec_path: &Path, raw: &str) -> ResolvedSpecPath {
    let path = PathBuf::from(raw);
    let declared = if path.is_absolute() {
        path
    } else {
        spec_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    };
    if declared.exists() {
        return ResolvedSpecPath {
            path: canonicalize_existing(&declared),
            declared: raw.to_string(),
            alias: None,
        };
    }
    if !Path::new(raw).is_absolute() {
        if let Some(alias_raw) = daedalus_to_threshold_raw(raw) {
            let alias_path = spec_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(alias_raw);
            if alias_path.exists() {
                return ResolvedSpecPath {
                    path: canonicalize_existing(&alias_path),
                    declared: raw.to_string(),
                    alias: Some("daedalus_to_threshold"),
                };
            }
        }
    }
    ResolvedSpecPath {
        path: declared,
        declared: raw.to_string(),
        alias: None,
    }
}

fn canonicalize_existing(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_spec_path(spec_path: &Path, raw: &str) -> PathBuf {
    resolve_spec_path_with_alias(spec_path, raw).path
}

fn daedalus_to_threshold_raw(raw: &str) -> Option<PathBuf> {
    let mut replaced = false;
    let mut out = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(name) if name == "daedalus" && !replaced => {
                out.push("threshold");
                replaced = true;
            }
            other => out.push(other.as_os_str()),
        }
    }
    if replaced {
        Some(out)
    } else {
        None
    }
}

trait ModelClient {
    fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse>;
}

const DEFAULT_OPENROUTER_API_ROOT: &str = "https://openrouter.ai/api/v1";
const OPENROUTER_BASE_URL_ENV: &str = "OPENROUTER_BASE_URL";

/// Resolve the OpenRouter-compatible API root into the one chat-completions
/// endpoint used by both live model runners. The raw value is supplied by the
/// caller so this function stays pure and easy to exercise without process
/// environment state.
fn resolve_openrouter_endpoint(raw: Option<&str>) -> anyhow::Result<reqwest::Url> {
    let root = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_OPENROUTER_API_ROOT);
    let mut url = reqwest::Url::parse(root)
        .map_err(|_| anyhow::anyhow!("{OPENROUTER_BASE_URL_ENV} must be an absolute URL"))?;

    let authority_start = root.find("://").map_or(0, |position| position + 3);
    let authority_end = root[authority_start..]
        .find(['/', '?', '#'])
        .map_or(root.len(), |position| authority_start + position);
    if root[authority_start..authority_end].contains('@')
        || url.username() != ""
        || url.password().is_some()
    {
        anyhow::bail!("{OPENROUTER_BASE_URL_ENV} must not contain credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("{OPENROUTER_BASE_URL_ENV} must not contain a query or fragment");
    }
    if url.host_str().is_none() {
        anyhow::bail!("{OPENROUTER_BASE_URL_ENV} must be an absolute URL");
    }
    let is_https = url.scheme().eq_ignore_ascii_case("https");
    let is_local_http = url.scheme().eq_ignore_ascii_case("http")
        && url.host_str().is_some_and(is_non_public_http_host);
    if !is_https && !is_local_http {
        anyhow::bail!(
            "{OPENROUTER_BASE_URL_ENV} must use HTTPS (HTTP is allowed only for private test or broker routes)"
        );
    }

    let path = url.path().trim_end_matches('/');
    if path.ends_with("/chat/completions") {
        anyhow::bail!(
            "{OPENROUTER_BASE_URL_ENV} expects an API root, not a chat completions endpoint"
        );
    }
    let endpoint_path = if path.is_empty() {
        "/chat/completions".to_string()
    } else {
        format!("{path}/chat/completions")
    };
    url.set_path(&endpoint_path);
    Ok(url)
}

fn is_non_public_http_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost") || is_tailscale_magic_dns_host(host) {
        return true;
    }
    let Ok(address) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    match address {
        std::net::IpAddr::V4(address) => {
            let [first, second, ..] = address.octets();
            address.is_loopback()
                || first == 10
                || (first == 172 && (16..=31).contains(&second))
                || (first == 192 && second == 168)
                || (first == 169 && second == 254)
                || (first == 100 && (64..=127).contains(&second))
        }
        std::net::IpAddr::V6(address) => {
            let first = address.segments()[0];
            address.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

fn is_tailscale_magic_dns_host(host: &str) -> bool {
    let normalized = host.to_ascii_lowercase();
    let Some(prefix) = normalized.strip_suffix(".ts.net") else {
        return false;
    };
    !prefix.is_empty() && prefix.split('.').all(|label| !label.is_empty())
}

struct OpenRouterClient {
    api_key: String,
    endpoint: reqwest::Url,
    http: reqwest::blocking::Client,
}

impl OpenRouterClient {
    fn from_config(config: &PromptModelConfig) -> anyhow::Result<Self> {
        Self::with_timeout(
            &config.credential_env,
            resolve_request_timeout(config.request_timeout_seconds),
        )
    }

    fn from_credential_env(credential_env: &str) -> anyhow::Result<Self> {
        Self::with_timeout(credential_env, resolve_request_timeout(None))
    }

    fn with_timeout(credential_env: &str, timeout: Duration) -> anyhow::Result<Self> {
        let api_key = std::env::var(credential_env).with_context(|| {
            format!("{credential_env} is not set; this runner requires a BYOK OpenRouter key")
        })?;
        let endpoint =
            resolve_openrouter_endpoint(std::env::var(OPENROUTER_BASE_URL_ENV).ok().as_deref())?;
        let http = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .context("building OpenRouter HTTP client")?;
        Ok(Self {
            api_key,
            endpoint,
            http,
        })
    }
}

/// Default per-request HTTP timeout. Deliberately generous (operator ruling
/// 2026-07-10: "make our timeouts much much longer — it's interesting to know
/// how long a model or agent will go"): a slow reasoning trace is data worth
/// waiting for, and per-task wall time is captured as `latency_ms` either way.
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 900;

/// Resolution order: explicit spec field, then `CRUCIBLE_REQUEST_TIMEOUT_SECS`
/// (set, non-empty, parseable), then the built-in default. Measurement
/// infrastructure only — never part of config identity.
fn resolve_request_timeout(spec_seconds: Option<u64>) -> Duration {
    if let Some(secs) = spec_seconds {
        return Duration::from_secs(secs);
    }
    if let Ok(raw) = std::env::var("CRUCIBLE_REQUEST_TIMEOUT_SECS") {
        if let Ok(secs) = raw.trim().parse::<u64>() {
            if !raw.trim().is_empty() && secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS)
}

impl ModelClient for OpenRouterClient {
    fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
        #[cfg(debug_assertions)]
        if let Ok(output) = std::env::var("CRUCIBLE_OPENROUTER_FIXTURE_OUTPUT") {
            return Ok(ModelResponse {
                output,
                response_id: Some(format!("fixture:{}", request.model)),
                response_model: Some(request.model.to_string()),
                input_units: Some(1),
                output_units: Some(1),
                total_units: Some(2),
                cost_usd: Some(0.0),
            });
        }

        let body = ChatCompletionRequest {
            model: request.model,
            messages: vec![
                ChatMessage {
                    role: "system",
                    content: request.system_prompt,
                },
                ChatMessage {
                    role: "user",
                    content: request.user_prompt,
                },
            ],
            max_output_units: request.max_output_units,
            temperature: request.temperature,
        };
        let response = self
            .http
            .post(self.endpoint.clone())
            .bearer_auth(&self.api_key)
            .header("HTTP-Referer", "https://github.com/misty-step/crucible")
            .header("X-OpenRouter-Title", "Crucible")
            .json(&body)
            .send()
            .context("sending OpenRouter chat completion request")?;

        let status = response.status();
        if !status.is_success() {
            let text = response
                .text()
                .unwrap_or_else(|_| "<failed to read response body>".to_string());
            anyhow::bail!(
                "OpenRouter chat completion failed with status {}: {}",
                status,
                truncate_for_error(&text)
            );
        }

        let response: ChatCompletionResponse = response
            .json()
            .context("parsing OpenRouter chat completion response")?;
        let choice = response
            .choices
            .into_iter()
            .next()
            .context("OpenRouter response had no choices")?;
        let output = chat_content_to_string(choice.message.content)
            .context("OpenRouter response choice had no text content")?;
        Ok(ModelResponse {
            output,
            response_id: response.id,
            response_model: response.model,
            input_units: response.usage.as_ref().and_then(|usage| usage.input_units),
            output_units: response.usage.as_ref().and_then(|usage| usage.output_units),
            total_units: response.usage.as_ref().and_then(|usage| usage.total_units),
            cost_usd: response.usage.and_then(|usage| usage.cost),
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct ModelRequest<'a> {
    model: &'a str,
    system_prompt: &'a str,
    user_prompt: &'a str,
    max_output_units: Option<u32>,
    temperature: Option<u32>,
}

#[derive(Debug)]
struct ModelResponse {
    output: String,
    response_id: Option<String>,
    response_model: Option<String>,
    input_units: Option<u64>,
    output_units: Option<u64>,
    total_units: Option<u64>,
    cost_usd: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    #[serde(rename = "max_tokens", skip_serializing_if = "Option::is_none")]
    max_output_units: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<u32>,
}

#[derive(Debug, Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    content: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ChatUsage {
    #[serde(rename = "prompt_tokens", default)]
    input_units: Option<u64>,
    #[serde(default)]
    #[serde(rename = "completion_tokens")]
    output_units: Option<u64>,
    #[serde(default)]
    #[serde(rename = "total_tokens")]
    total_units: Option<u64>,
    #[serde(default)]
    cost: Option<f64>,
}

fn chat_content_to_string(content: serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(text) => Some(text),
        serde_json::Value::Null => Some(String::new()),
        serde_json::Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                    out.push_str(text);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Grade a model response against a declared rubric. Returns `Err` for a
/// `Regex` variant whose `pattern` fails to compile — a malformed pattern is
/// a spec error surfaced at grading time here (and, before any model call
/// runs, at `crucible validate`/preflight time — see `check_prompt_regexes`),
/// never a panic.
fn prompt_expectation_passes(
    output: &str,
    expectation: &PromptExpectation,
) -> anyhow::Result<bool> {
    Ok(match expectation {
        PromptExpectation::Exact { value } => output.trim() == value.trim(),
        PromptExpectation::Contains { value } => output.contains(value),
        PromptExpectation::CaseInsensitiveContains { value } => {
            output.to_lowercase().contains(&value.to_lowercase())
        }
        PromptExpectation::Regex { pattern } => {
            compile_expectation_regex(pattern)?.is_match(output)
        }
        PromptExpectation::StrictJson { value } => {
            match serde_json::from_str::<serde_json::Value>(output.trim()) {
                Ok(parsed) => parsed == *value,
                Err(_) => false,
            }
        }
        PromptExpectation::PythonUnitTest {
            test_source,
            timeout_ms,
        } => python_unit_test_passes(output, test_source, *timeout_ms)?,
    })
}

fn python_unit_test_passes(
    solution_source: &str,
    test_source: &str,
    timeout_ms: Option<u64>,
) -> anyhow::Result<bool> {
    let root = unique_temp_dir("crucible-python-unit")?;
    let result = run_python_unit_test_in(&root, solution_source, test_source, timeout_ms);
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn run_python_unit_test_in(
    root: &Path,
    solution_source: &str,
    test_source: &str,
    timeout_ms: Option<u64>,
) -> anyhow::Result<bool> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("creating python unit test directory {}", root.display()))?;
    std::fs::write(root.join("solution.py"), solution_source)
        .with_context(|| format!("writing {}", root.join("solution.py").display()))?;
    std::fs::write(root.join("test_solution.py"), test_source)
        .with_context(|| format!("writing {}", root.join("test_solution.py").display()))?;

    let mut child = Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg("import sys; sys.path.insert(0, '.'); exec(open('test_solution.py', encoding='utf-8').read())")
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning python3 for python_unit_test expectation")?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.unwrap_or(3000));
    loop {
        if let Some(status) = child
            .try_wait()
            .context("checking python unit test status")?
        {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn unique_temp_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..100u32 {
        let path = base.join(format!(
            "{prefix}-{}-{}-{attempt}",
            std::process::id(),
            temp_dir_nonce()?
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("creating temporary directory {}", path.display()))
            }
        }
    }
    anyhow::bail!("could not allocate a unique temporary directory for {prefix}")
}

fn temp_dir_nonce() -> anyhow::Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?
        .as_nanos())
}

/// Current Unix-seconds timestamp — the only clock read in the drift-check
/// path; [`crucible_core::CalibrationRecord::drift_checked_at`] is otherwise
/// entirely caller-supplied.
fn unix_now_seconds() -> anyhow::Result<i64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?
        .as_secs();
    Ok(secs as i64)
}

/// Load a prior run's decisive calibration verdicts from its
/// `agentic-judge-run.json` evidence file, keyed by task id — the baseline
/// [`probe_drift`] compares this run's probe set against
/// (`AgenticJudgeConfig::previous_evidence_path`). Only tasks that carried a
/// known `expected_pass` in the prior run count as probe tasks, and only a
/// decisive (`pass`/`fail`) verdict is recorded — an `unknown` verdict is
/// excluded, matching how the current run's own probe set is built.
fn load_previous_probe_verdicts(path: &Path) -> anyhow::Result<BTreeMap<String, bool>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading previous calibration evidence {}", path.display()))?;
    let evidence: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing previous calibration evidence {}", path.display()))?;
    let tasks = evidence
        .get("tasks")
        .and_then(|v| v.as_array())
        .with_context(|| {
            format!(
                "previous calibration evidence {} has no \"tasks\" array",
                path.display()
            )
        })?;
    let mut verdicts = BTreeMap::new();
    for task in tasks {
        if task
            .get("expected_pass")
            .and_then(|v| v.as_bool())
            .is_none()
        {
            continue; // not a calibration probe in the prior run
        }
        let Some(task_id) = task.get("task_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let verdict = match task.get("verdict").and_then(|v| v.as_str()) {
            Some("pass") => true,
            Some("fail") => false,
            _ => continue, // unknown or missing — not decisive, excluded
        };
        verdicts.insert(task_id.to_string(), verdict);
    }
    Ok(verdicts)
}

/// Compile a `Regex` expectation's pattern, with an error that names the
/// pattern rather than surfacing the raw `regex` crate error alone.
fn compile_expectation_regex(pattern: &str) -> anyhow::Result<regex::Regex> {
    regex::Regex::new(pattern)
        .with_context(|| format!("prompt expectation regex {pattern:?} failed to compile"))
}

fn expectation_kind(expectation: &PromptExpectation) -> &'static str {
    match expectation {
        PromptExpectation::Exact { .. } => "exact",
        PromptExpectation::Contains { .. } => "contains",
        PromptExpectation::CaseInsensitiveContains { .. } => "case_insensitive_contains",
        PromptExpectation::Regex { .. } => "regex",
        PromptExpectation::StrictJson { .. } => "strict_json",
        PromptExpectation::PythonUnitTest { .. } => "python_unit_test",
    }
}

fn expectation_value(expectation: &PromptExpectation) -> String {
    match expectation {
        PromptExpectation::Exact { value }
        | PromptExpectation::Contains { value }
        | PromptExpectation::CaseInsensitiveContains { value } => value.clone(),
        PromptExpectation::Regex { pattern } => pattern.clone(),
        PromptExpectation::StrictJson { value } => value.to_string(),
        PromptExpectation::PythonUnitTest {
            test_source,
            timeout_ms,
        } => format!("timeout={}:{}", timeout_ms.unwrap_or(3000), test_source),
    }
}

/// Current wall-clock time as an RFC 3339 string, for a [`TraceStep`]'s
/// `timestamp`. `Trace`/`TraceStep` themselves never read the clock (the
/// same reproducibility discipline as `Provenance`/`EvaluationCard`) — only
/// the runner, which already owns the run's non-reproducible side effects
/// (the live model call), supplies it.
fn now_rfc3339() -> String {
    crate::run_store::rfc3339_millis(OffsetDateTime::now_utc())
}

/// Append one ordered [`TraceStep`] to `steps`, stamping it with the next
/// `sequence` value and the current time. Centralizes the "sequence is
/// gapless and ascending from 0" invariant the trace consumers rely on
/// (backlog 030) so no call site has to track the counter by hand.
fn push_trace_step(
    steps: &mut Vec<TraceStep>,
    sequence: &mut u64,
    kind: &str,
    label: &str,
    detail: serde_json::Value,
    outcome: Option<&str>,
) {
    steps.push(TraceStep {
        sequence: *sequence,
        timestamp: now_rfc3339(),
        kind: kind.to_string(),
        label: label.to_string(),
        detail,
        outcome: outcome.map(str::to_string),
    });
    *sequence += 1;
}

fn truncate_for_error(text: &str) -> String {
    const LIMIT: usize = 320;
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= LIMIT {
        compact
    } else {
        format!("{}...", &compact[..LIMIT])
    }
}

fn load_cerberus_receipt_bundle(path: &Path) -> anyhow::Result<CerberusReviewReceiptBundle> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading Cerberus receipt bundle {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "parsing {} as a Cerberus ReviewReceiptBundle",
            path.display()
        )
    })
}

fn validate_cerberus_receipt(
    receipt: &CerberusReviewReceiptBundle,
    path: &Path,
) -> anyhow::Result<()> {
    if receipt.schema_version != "cerberus.review_receipt_bundle.v1" {
        anyhow::bail!(
            "{} has unsupported schema_version {:?}",
            path.display(),
            receipt.schema_version
        );
    }
    if receipt.validation.status != "passed" {
        anyhow::bail!(
            "{} is not trusted for grading: validation.status={:?}",
            path.display(),
            receipt.validation.status
        );
    }
    Ok(())
}

fn receipt_artifact_uri_matches(
    receipt_uri: &str,
    declared_artifact: &str,
    resolved: &Path,
) -> bool {
    if receipt_uri == declared_artifact || receipt_uri == resolved.display().to_string() {
        return true;
    }
    let receipt_path = Path::new(receipt_uri);
    if receipt_path.is_absolute() {
        receipt_path == resolved
    } else {
        resolved.ends_with(receipt_path)
    }
}

#[derive(Debug, Deserialize)]
struct DaedalusTrial {
    run_id: String,
    #[serde(default)]
    arena_id: Option<String>,
    #[serde(default)]
    arena_version: Option<String>,
    #[serde(default)]
    composition_hash: Option<String>,
    task_id: String,
    #[serde(default)]
    trial: Option<u64>,
    candidate_id: String,
    #[serde(default)]
    candidate_kind: Option<String>,
    #[serde(default)]
    reward: Option<f64>,
    #[serde(default)]
    recall: Option<f64>,
    #[serde(default)]
    false_positives: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    scorer_error: Option<String>,
    #[serde(default)]
    findings: Option<Vec<KeyFinding>>,
    #[serde(default)]
    artifacts: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CerberusReviewReceiptBundle {
    schema_version: String,
    artifact_id: String,
    harness: String,
    #[serde(default)]
    model: Option<String>,
    artifact_uri: String,
    validation: CerberusReceiptValidation,
}

#[derive(Debug, Deserialize)]
struct CerberusReceiptValidation {
    status: String,
    #[serde(default)]
    trusted_for_posting: bool,
}

#[derive(Debug)]
struct KeyRecallTaskScore {
    matched: u64,
    missed: u64,
    false_positives: u64,
    expected_defects: u64,
    grade: crucible_core::SpanGrade,
}

impl Default for KeyRecallTaskScore {
    fn default() -> Self {
        Self {
            matched: 0,
            missed: 0,
            false_positives: 0,
            expected_defects: 0,
            grade: crucible_core::SpanGrade {
                matched_ids: Vec::new(),
                missed_ids: Vec::new(),
                false_positives: 0,
            },
        }
    }
}

fn daedalus_reliability_failure(trial: &DaedalusTrial) -> Option<ReliabilityFailure> {
    if let Some(detail) = trial.error.as_deref().filter(|detail| !detail.is_empty()) {
        return Some(ReliabilityFailure {
            task_id: trial.task_id.clone(),
            run_id: trial.run_id.clone(),
            trial: trial.trial,
            class: "execution".to_string(),
            stage: "run".to_string(),
            code: "daedalus_execution_failed".to_string(),
            retryable: false,
            detail: detail.to_string(),
        });
    }
    trial
        .scorer_error
        .as_deref()
        .filter(|detail| !detail.is_empty())
        .map(|detail| ReliabilityFailure {
            task_id: trial.task_id.clone(),
            run_id: trial.run_id.clone(),
            trial: trial.trial,
            class: "input".to_string(),
            stage: "score".to_string(),
            code: "daedalus_scorer_failed".to_string(),
            retryable: false,
            detail: detail.to_string(),
        })
}

fn task_result_is_reliability_failure_fields(
    error: Option<&str>,
    scorer_error: Option<&str>,
) -> bool {
    error.is_some_and(|detail| !detail.is_empty())
        || scorer_error.is_some_and(|detail| !detail.is_empty())
}

fn task_result_is_reliability_failure(task: &TaskResult) -> bool {
    task_result_is_reliability_failure_fields(task.error.as_deref(), task.scorer_error.as_deref())
}

fn aggregate_key_recall_totals(task_results: &[TaskResult]) -> (u64, u64, u64) {
    task_results
        .iter()
        .filter(|task| !task_result_is_reliability_failure(task))
        .fold((0, 0, 0), |(matched, expected, disputed), task| {
            (
                matched + task.matched,
                expected + task.expected_defects,
                disputed + task.false_positives,
            )
        })
}

#[derive(Debug, Serialize)]
struct SpecRunEvidence<'a> {
    schema_version: &'static str,
    spec_id: String,
    spec: String,
    runner: RunnerKind,
    corpus: CorpusEvidence,
    score: &'a Score,
    totals: Totals,
    #[serde(skip_serializing_if = "Option::is_none")]
    reliability_failure: Option<ReliabilityFailure>,
    tasks: &'a [TaskResult],
    /// pass^k task-consistency (backlog 015): `None` unless every task in this
    /// run shares the same trial count `k ≥ 2` — an uneven repetition count
    /// has no single `k` to report a consistency rate for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pass_k: Option<&'a PassKScore>,
    /// Empirical pass@k: at least one successful trial per task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pass_at_k: Option<&'a PassAtKScore>,
}

/// pass^k over one run's tasks: `k` repeated trials per task, scored as
/// PASSED (`k` for `k`) only when *every* trial fully matched the adjudicated
/// key (zero missed defects, zero false positives) — the same "task counts as
/// solved iff every trial earned full reward" bar
/// [`crucible_core::Leaderboard`]'s `solve_rate` uses. `score` is a Wilson
/// proportion over tasks (the independence unit — trials of the same task are
/// correlated), not trials.
#[derive(Debug, Serialize)]
struct PassKScore {
    k: u64,
    score: Score,
}

#[derive(Debug, Serialize)]
struct DaedalusTrialsEvidence {
    arena_dir: String,
    trials_jsonl: String,
    declared_arena_dir: String,
    declared_trials_jsonl: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    arena_dir_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trials_jsonl_alias: Option<String>,
    arena_id: String,
    arena_version: String,
    composition_hash: String,
    candidate_id: String,
    selected_tasks: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum CorpusEvidence {
    DaedalusTrials(Box<DaedalusTrialsEvidence>),
    CerberusReceiptBundles {
        candidate_id: String,
        tasks: Vec<CerberusReceiptEvidence>,
    },
}

#[derive(Debug, Serialize)]
struct PromptRunEvidence<'a> {
    schema_version: &'static str,
    spec_id: String,
    spec: String,
    runner: RunnerKind,
    provider: ModelProvider,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_units: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_allowlist: Vec<String>,
    system_prompt_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_variant: Option<&'a str>,
    score: &'a Score,
    totals: PromptTotals,
    tasks: &'a [PromptTaskResult],
}

#[derive(Debug, Serialize)]
struct PromptTotals {
    tasks: u64,
    passed: u64,
    failed: u64,
}

#[derive(Debug, Serialize)]
struct PromptTaskResult {
    task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_file: Option<String>,
    prompt_hash: String,
    rubric_hash: String,
    expectation: PromptExpectation,
    passed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tracked_results: Vec<TrackedCheckResult>,
    output: String,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_id: Option<String>,
    requested_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_model: Option<String>,
    #[serde(rename = "prompt_tokens", skip_serializing_if = "Option::is_none")]
    input_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "completion_tokens")]
    output_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "total_tokens")]
    total_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
}

#[derive(Debug, Serialize)]
struct TrackedCheckResult {
    id: String,
    passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackedFailure {
    pub evidence_path: String,
    pub task_id: String,
    pub check_id: String,
}

/// Read tracked-check failures from a completed run's prompt evidence. This is
/// intentionally post-run: strict tracked mode promotes diagnostic checks into
/// a process exit code without changing the score or persisted record.
pub(crate) fn tracked_failures(report: &RunReport) -> anyhow::Result<Vec<TrackedFailure>> {
    let mut failures = Vec::new();
    for eval in &report.evals {
        for artifact in &eval.artifacts {
            if !artifact.ends_with("prompt-run.json") {
                continue;
            }
            let bytes = std::fs::read(artifact)
                .with_context(|| format!("reading prompt evidence {artifact}"))?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing prompt evidence {artifact}"))?;
            let tasks = value
                .get("tasks")
                .and_then(serde_json::Value::as_array)
                .with_context(|| format!("{artifact} is prompt evidence without a tasks array"))?;
            for task in tasks {
                let task_id = task
                    .get("task_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unknown>")
                    .to_string();
                let Some(tracked_results) = task
                    .get("tracked_results")
                    .and_then(serde_json::Value::as_array)
                else {
                    continue;
                };
                for check in tracked_results {
                    if check
                        .get("passed")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true)
                    {
                        continue;
                    }
                    failures.push(TrackedFailure {
                        evidence_path: artifact.clone(),
                        task_id: task_id.clone(),
                        check_id: check
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("<unknown>")
                            .to_string(),
                    });
                }
            }
        }
    }
    Ok(failures)
}

pub(crate) fn format_tracked_failures(failures: &[TrackedFailure]) -> String {
    failures
        .iter()
        .map(|failure| {
            format!(
                "{}:{} ({})",
                failure.task_id, failure.check_id, failure.evidence_path
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Serialize)]
struct AgenticJudgeEvidence<'a> {
    schema_version: &'static str,
    spec_id: String,
    spec: String,
    runner: RunnerKind,
    provider: ModelProvider,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_allowlist: Vec<String>,
    system_prompt_hash: String,
    score: &'a Score,
    totals: PromptTotals,
    tasks: &'a [AgenticJudgeTaskResult],
    /// The judge's calibration against the deterministic tier on this run's
    /// calibration tasks (backlog 012). `None` when the run declared none.
    #[serde(skip_serializing_if = "Option::is_none")]
    calibration: Option<&'a CalibrationRecord>,
    /// Judge-specific cost/latency/failure-rate for this run (report §6 item
    /// 11), distinct from any candidate-side generation cost — this runner
    /// judges authored candidate strings, so every call here is a judge call.
    judge_stats: JudgeRunStats,
}

/// Judge-specific aggregate stats for one run: total/mean latency, total
/// cost (when the provider reported one), and how often the judge answered
/// `UNKNOWN` rather than a decisive verdict — the judge's own failure-to-decide
/// rate, distinguishable from any candidate-generation cost/latency tracked
/// elsewhere.
#[derive(Debug, Serialize)]
struct JudgeRunStats {
    call_count: u64,
    total_latency_ms: u64,
    mean_latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cost_usd: Option<f64>,
    unknown_verdict_count: u64,
    failure_rate: f64,
}

#[derive(Debug, Serialize)]
struct AgenticJudgeTaskResult {
    task_id: String,
    prompt_hash: String,
    rubric_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_pass: Option<bool>,
    /// The judge's verdict, tri-state: `"pass"`, `"fail"`, or `"unknown"`
    /// (report §6 item 8). The authoritative field — `passed` below is a
    /// bool mirror kept only for the shared prompt/judge evidence ingestion
    /// path in `run_store.rs`.
    verdict: &'static str,
    passed: bool,
    output: String,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_id: Option<String>,
    requested_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_model: Option<String>,
    #[serde(rename = "prompt_tokens", skip_serializing_if = "Option::is_none")]
    input_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "completion_tokens")]
    output_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "total_tokens")]
    total_units: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
}

#[derive(Debug, Serialize)]
struct CerberusReceiptEvidence {
    task_id: String,
    artifact: String,
    receipt_bundle: String,
    receipt_artifact_uri: String,
    artifact_uri_matches: bool,
    harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    validation_status: String,
    trusted_for_posting: bool,
}

#[derive(Debug, Serialize)]
struct Totals {
    trials: u64,
    matched: u64,
    expected_defects: u64,
    disputed: u64,
    recoverable_misses: u64,
}

#[derive(Debug, Serialize)]
struct TaskResult {
    task_id: String,
    run_id: String,
    trial: Option<u64>,
    candidate_id: String,
    candidate_kind: Option<String>,
    arena_id: Option<String>,
    arena_version: Option<String>,
    composition_hash: Option<String>,
    key: String,
    findings: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    dropped_invalid: usize,
    matched: u64,
    matched_ids: Vec<String>,
    missed: u64,
    missed_ids: Vec<String>,
    disputed: u64,
    false_positives: u64,
    recoverable_misses: u64,
    expected_defects: u64,
    daedalus_reward: Option<f64>,
    daedalus_recall: Option<f64>,
    daedalus_false_positives: Option<u64>,
    error: Option<String>,
    scorer_error: Option<String>,
    artifacts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_validation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_trusted_for_posting: Option<bool>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    #[test]
    fn openrouter_endpoint_defaults_to_the_exact_legacy_endpoint() {
        assert_eq!(
            super::resolve_openrouter_endpoint(None)
                .expect("default endpoint")
                .as_str(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            super::resolve_openrouter_endpoint(Some("   "))
                .expect("blank endpoint")
                .as_str(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
    }

    #[test]
    fn openrouter_endpoint_preserves_mint_path_prefix_and_trailing_slash() {
        for root in [
            "https://mint.example/proxy/https/openrouter.ai/api/v1",
            "https://mint.example/proxy/https/openrouter.ai/api/v1/",
        ] {
            assert_eq!(
                super::resolve_openrouter_endpoint(Some(root))
                    .expect("Mint-compatible endpoint")
                    .as_str(),
                "https://mint.example/proxy/https/openrouter.ai/api/v1/chat/completions"
            );
        }
    }

    #[test]
    fn openrouter_endpoint_rejects_completion_endpoint_roots() {
        for root in [
            "https://example.com/api/v1/chat/completions",
            "https://example.com/api/v1/chat/completions/",
        ] {
            let error = super::resolve_openrouter_endpoint(Some(root))
                .expect_err("completion endpoint must not be treated as an API root");
            assert!(
                error
                    .to_string()
                    .contains("OPENROUTER_BASE_URL expects an API root"),
                "error should explain the API-root contract"
            );
        }
    }

    #[test]
    fn openrouter_endpoint_rejects_unsafe_roots() {
        for root in [
            "openrouter.ai/api/v1",
            "https://user:password\x40example.com/api/v1",
            "https://@example.com/api/v1",
            "https://example.com/api/v1?token=placeholder",
            "https://example.com/api/v1#fragment",
            "http://example.com/api/v1",
            "ftp://127.0.0.1/api/v1",
        ] {
            assert!(
                super::resolve_openrouter_endpoint(Some(root)).is_err(),
                "unsafe endpoint should be rejected"
            );
        }
    }

    #[test]
    fn openrouter_endpoint_allows_non_public_http_hosts() {
        for root in [
            "http://127.0.0.1:1234/proxy/openrouter",
            "http://[::1]:1234/proxy/openrouter",
            "http://localhost:1234/proxy/openrouter",
            "http://10.0.0.2:1234/proxy/openrouter",
            "http://172.16.0.2:1234/proxy/openrouter",
            "http://192.168.0.2:1234/proxy/openrouter",
            "http://169.254.1.2:1234/proxy/openrouter",
            "http://[fe80::1]:1234/proxy/openrouter",
            "http://100.108.0.89:4949/proxy/https/openrouter.ai/api/v1",
        ] {
            assert!(
                super::resolve_openrouter_endpoint(Some(root)).is_ok(),
                "non-public HTTP endpoint should be allowed"
            );
        }
    }

    #[test]
    fn openrouter_endpoint_allows_tailscale_magicdns_http() {
        for root in [
            "http://mint.tail5f5eb4.ts.net:4949/proxy/https/openrouter.ai/api/v1",
            "http://MINT.TAIL5F5EB4.TS.NET:4949/proxy/https/openrouter.ai/api/v1",
        ] {
            assert!(
                super::resolve_openrouter_endpoint(Some(root)).is_ok(),
                "Tailscale MagicDNS HTTP endpoint should be allowed"
            );
        }
    }

    #[test]
    fn openrouter_endpoint_rejects_public_http_hosts() {
        for root in [
            "http://203.0.113.10:4949/proxy/https/openrouter.ai/api/v1",
            "http://example.com:4949/proxy/https/openrouter.ai/api/v1",
            "http://ts.net:4949/proxy/https/openrouter.ai/api/v1",
            "http://.ts.net:4949/proxy/https/openrouter.ai/api/v1",
            "http://mint..ts.net:4949/proxy/https/openrouter.ai/api/v1",
        ] {
            assert!(
                super::resolve_openrouter_endpoint(Some(root)).is_err(),
                "public or malformed HTTP endpoint should be rejected"
            );
        }
    }

    #[test]
    fn request_timeout_resolution_spec_beats_env_beats_default() {
        // Env-mutating: serialized by taking a process-wide lock name unique
        // to this test's env var usage.
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap();

        std::env::remove_var("CRUCIBLE_REQUEST_TIMEOUT_SECS");
        assert_eq!(
            super::resolve_request_timeout(None),
            std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
        );

        std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "120");
        assert_eq!(
            super::resolve_request_timeout(None),
            std::time::Duration::from_secs(120)
        );
        // Explicit spec field beats the env.
        assert_eq!(
            super::resolve_request_timeout(Some(33)),
            std::time::Duration::from_secs(33)
        );

        // Set-but-empty and garbage fall through to the default.
        std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "");
        assert_eq!(
            super::resolve_request_timeout(None),
            std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
        );
        std::env::set_var("CRUCIBLE_REQUEST_TIMEOUT_SECS", "soon");
        assert_eq!(
            super::resolve_request_timeout(None),
            std::time::Duration::from_secs(super::DEFAULT_REQUEST_TIMEOUT_SECS)
        );
        std::env::remove_var("CRUCIBLE_REQUEST_TIMEOUT_SECS");
    }

    use super::*;

    static OPENROUTER_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvVarRestore {
        name: &'static str,
        value: Option<std::ffi::OsString>,
    }

    impl EnvVarRestore {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                value: std::env::var_os(name),
            }
        }
    }

    impl Drop for EnvVarRestore {
        fn drop(&mut self) {
            if let Some(value) = self.value.take() {
                std::env::set_var(self.name, value);
            } else {
                std::env::remove_var(self.name);
            }
        }
    }

    #[test]
    fn prompt_and_agentic_constructors_share_the_resolved_endpoint() {
        let _guard = OPENROUTER_ENV_LOCK.lock().unwrap();
        let _base_url_restore = EnvVarRestore::new(OPENROUTER_BASE_URL_ENV);
        std::env::set_var(
            OPENROUTER_BASE_URL_ENV,
            "https://mint.example/proxy/https/openrouter.ai/api/v1/",
        );
        std::env::set_var("CRUCIBLE_PROMPT_TEST_KEY", "unit-test-prompt-key");
        std::env::set_var("CRUCIBLE_AGENTIC_TEST_KEY", "unit-test-agentic-key");

        let prompt = OpenRouterClient::from_config(&PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "test/model".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "CRUCIBLE_PROMPT_TEST_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: Some(5),
            prompt_variants: Vec::new(),
        })
        .expect("prompt benchmark constructor");
        let agentic = OpenRouterClient::from_credential_env("CRUCIBLE_AGENTIC_TEST_KEY")
            .expect("agentic judge constructor");

        assert_eq!(prompt.endpoint, agentic.endpoint);
        assert_eq!(
            prompt.endpoint.as_str(),
            "https://mint.example/proxy/https/openrouter.ai/api/v1/chat/completions"
        );

        std::env::remove_var("CRUCIBLE_PROMPT_TEST_KEY");
        std::env::remove_var("CRUCIBLE_AGENTIC_TEST_KEY");
    }

    #[test]
    fn openrouter_client_posts_to_the_override_with_bearer_auth() {
        let _guard = OPENROUTER_ENV_LOCK.lock().unwrap();
        let _base_url_restore = EnvVarRestore::new(OPENROUTER_BASE_URL_ENV);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let address = listener.local_addr().expect("loopback server address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept OpenRouter request");
            let mut request = Vec::new();
            let header_end = loop {
                let mut chunk = [0_u8; 4096];
                let count = std::io::Read::read(&mut stream, &mut chunk).expect("read request");
                assert!(count > 0, "client closed before sending request headers");
                request.extend_from_slice(&chunk[..count]);
                if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.split_once(':').and_then(|(name, value)| {
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().expect("content length"))
                    })
                })
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let mut chunk = [0_u8; 4096];
                let count =
                    std::io::Read::read(&mut stream, &mut chunk).expect("read request body");
                assert!(count > 0, "client closed before sending request body");
                request.extend_from_slice(&chunk[..count]);
            }

            let response_body = r#"{"id":"wire-test","model":"test/model","choices":[{"message":{"content":"wire-ok"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write response");
            String::from_utf8(request).expect("request is valid UTF-8")
        });

        std::env::remove_var("CRUCIBLE_OPENROUTER_FIXTURE_OUTPUT");
        std::env::set_var(
            OPENROUTER_BASE_URL_ENV,
            format!("http://{address}/proxy/https/openrouter.ai/api/v1/"),
        );
        std::env::set_var("CRUCIBLE_WIRE_TEST_KEY", "unit-test-bearer");
        let client =
            OpenRouterClient::with_timeout("CRUCIBLE_WIRE_TEST_KEY", Duration::from_secs(5))
                .expect("build loopback OpenRouter client");
        let response = client
            .complete(ModelRequest {
                model: "test/model",
                system_prompt: "Answer exactly.",
                user_prompt: "Say wire-ok.",
                max_output_units: Some(8),
                temperature: Some(0),
            })
            .expect("loopback completion");
        let request = server.join().expect("loopback server thread");

        let request_line = request.lines().next().expect("request line");
        assert_eq!(
            request_line.split_whitespace().collect::<Vec<_>>(),
            vec![
                "POST",
                "/proxy/https/openrouter.ai/api/v1/chat/completions",
                "HTTP/1.1"
            ]
        );
        let authorization = request.lines().find_map(|line| {
            line.split_once(':').and_then(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    .then_some(value.trim())
            })
        });
        assert_eq!(authorization, Some("Bearer unit-test-bearer"));
        assert_eq!(response.output, "wire-ok");

        std::env::remove_var("CRUCIBLE_WIRE_TEST_KEY");
    }

    fn minimal_spec(title: Option<&str>, task: &str) -> EvalSpec {
        EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: String::new(),
            title: title.map(str::to_string),
            context: None,
            task: task.to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest::default(),
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        }
    }

    #[test]
    fn eval_report_title_prefers_the_declared_title_over_task() {
        let spec = minimal_spec(Some("Human display name"), "code-review");
        assert_eq!(eval_report_title(&spec, "fallback"), "Human display name");
    }

    #[test]
    fn eval_report_title_falls_back_to_task_when_no_title_is_declared() {
        let spec = minimal_spec(None, "code-review");
        assert_eq!(eval_report_title(&spec, "fallback"), "code-review");
    }

    #[test]
    fn eval_report_title_falls_back_to_the_named_default_when_neither_is_set() {
        let spec = minimal_spec(None, "");
        assert_eq!(
            eval_report_title(&spec, "Declared eval spec"),
            "Declared eval spec"
        );
    }

    #[test]
    fn eval_report_title_ignores_a_blank_declared_title() {
        let spec = minimal_spec(Some("   "), "code-review");
        assert_eq!(eval_report_title(&spec, "fallback"), "code-review");
    }

    #[test]
    fn truncate_for_summary_leaves_short_text_untouched() {
        assert_eq!(truncate_for_summary("hello harbor", 2000), "hello harbor");
    }

    #[test]
    fn truncate_for_summary_truncates_and_marks_long_text() {
        let long = "a".repeat(50);
        let truncated = truncate_for_summary(&long, 10);
        assert_eq!(truncated, format!("{}\n...[truncated]", "a".repeat(10)));
    }

    fn harbor_task_specs(ids: &[&str]) -> Vec<HarborTaskSpec> {
        ids.iter()
            .map(|id| HarborTaskSpec {
                task_id: (*id).to_string(),
                task_dir: format!("tasks/{id}"),
            })
            .collect()
    }

    #[test]
    fn harbor_task_selector_filters_in_declared_order_and_empty_means_all() {
        let tasks = harbor_task_specs(&["task-a", "task-b", "task-c"]);
        let selected = select_harbor_tasks(&tasks, &["task-c".into(), "task-a".into()])
            .expect("known task selectors");
        assert_eq!(
            selected
                .iter()
                .map(|task| task.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["task-a", "task-c"]
        );
        let all = select_harbor_tasks(&tasks, &[]).expect("empty selector runs all tasks");
        assert_eq!(all.len(), tasks.len());
    }

    #[test]
    fn harbor_task_selector_rejects_unknown_ids() {
        let tasks = harbor_task_specs(&["task-a", "task-b"]);
        let err = select_harbor_tasks(&tasks, &["missing".into()]).unwrap_err();
        assert!(err.to_string().contains("unknown Harbor task ID(s)"));
        assert!(err.to_string().contains("missing"));
    }

    #[test]
    fn harbor_task_selector_rejects_duplicate_ids() {
        let tasks = harbor_task_specs(&["task-a", "task-b"]);
        let err = select_harbor_tasks(&tasks, &["task-a".into(), "task-a".into()]).unwrap_err();
        assert!(err.to_string().contains("duplicate --task selector"));
    }

    #[test]
    fn harbor_task_selector_rejects_duplicate_declared_ids_before_selection() {
        let tasks = harbor_task_specs(&["task-a", "task-a", "task-b"]);
        for requested in [Vec::new(), vec!["task-b".to_string()]] {
            let err = select_harbor_tasks(&tasks, &requested).unwrap_err();
            assert!(err.to_string().contains("duplicate Harbor task ID"));
            assert!(err.to_string().contains("task-a"));
        }
    }

    #[test]
    fn harbor_task_selector_rejects_non_harbor_runners_before_dispatch() {
        let spec = minimal_spec(None, "key-recall");
        let runner = RunnerSpec {
            kind: RunnerKind::KeyRecall,
            corpus: CorpusSpec::DaedalusTrials {
                arena_dir: "arena".to_string(),
                trials_jsonl: "trials.jsonl".to_string(),
                candidate_id: "candidate".to_string(),
                tasks: Vec::new(),
            },
        };
        let err = run_runner_with_harbor_tasks(
            &spec,
            &runner,
            Path::new("spec.json"),
            Path::new("out"),
            &RunOptions::default(),
            &["task-a".to_string()],
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("--task is supported only with a harbor_task runner"));
    }

    #[test]
    fn harbor_mount_preflight_accepts_task_and_output_paths_under_home() {
        let home = std::env::var("HOME").expect("HOME must be set to run this test");
        let under_home = Path::new(&home).join("crucible-harbor-test-marker-that-need-not-exist");
        assert!(require_harbor_mount_under_home("task_dir", &under_home).is_ok());
        assert!(require_harbor_mount_under_home("job output directory", &under_home).is_ok());
    }

    #[test]
    fn harbor_mount_preflight_refuses_task_and_output_paths_outside_home() {
        for kind in ["task_dir", "job output directory"] {
            let err =
                require_harbor_mount_under_home(kind, Path::new("/etc/definitely-not-under-home"))
                    .unwrap_err();
            assert!(err.to_string().contains(kind));
            assert!(err.to_string().contains("outside $HOME"));
            assert!(err.to_string().contains("RewardFileNotFoundError"));
        }
    }

    #[test]
    fn harbor_runner_refuses_an_outside_home_output_before_cli_preflight() {
        let mut spec = minimal_spec(None, "harbor-mount-preflight");
        spec.graders = crucible_core::GraderManifest {
            graders: vec![crucible_core::Grader {
                id: "harbor_verifier".to_string(),
                kind: GraderKind::Deterministic,
            }],
        };
        let runner = RunnerSpec {
            kind: RunnerKind::HarborTask,
            corpus: CorpusSpec::HarborTasks {
                config: HarborRunConfig {
                    agent: "oracle".to_string(),
                    agent_import_path: None,
                    model: None,
                    job_timeout_ms: None,
                    resource_envelope: None,
                    agent_kwargs: BTreeMap::new(),
                    agent_allowed_hosts: Vec::new(),
                },
                tasks: vec![HarborTaskSpec {
                    task_id: "never-reached".to_string(),
                    task_dir: "also-never-reached".to_string(),
                }],
            },
        };

        let err = run_harbor_task(
            &spec,
            &runner,
            Path::new("/etc/spec-is-not-read.json"),
            Path::new("/etc/crucible-harbor-output-is-not-created"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("job output directory"));
        assert!(err.to_string().contains("outside $HOME"));
        assert!(err.to_string().contains("RewardFileNotFoundError"));
    }

    #[test]
    fn harbor_command_uses_exactly_one_named_agent_flag() {
        let config = HarborRunConfig {
            agent: "oracle".to_string(),
            agent_import_path: None,
            model: Some("openai/gpt-4o".to_string()),
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::new(),
            agent_allowed_hosts: Vec::new(),
        };
        let command = build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs/task"),
            None,
        )
        .unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "run",
                "-p",
                "/tmp/task",
                "-a",
                "oracle",
                "-o",
                "/tmp/jobs/task",
                "--job-name",
                "run",
                "-y",
                "-k",
                "1",
                "-n",
                "1",
                "--max-retries",
                "0",
                "-m",
                "openai/gpt-4o",
            ]
        );
        assert!(
            command
                .get_args()
                .all(|arg| arg != std::ffi::OsStr::new("--agent-import-path")),
            "named Harbor runs must not receive a custom import flag"
        );
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != std::ffi::OsStr::new("PYTHONPATH")),
            "named Harbor runs must not rewrite PYTHONPATH"
        );
        for forbidden in [
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "DOCKER_CONFIG",
            "PYTHONPATH",
        ] {
            assert!(
                command
                    .get_envs()
                    .all(|(key, _)| key != std::ffi::OsStr::new(forbidden)),
                "named Harbor runs must omit {forbidden}"
            );
        }
        assert!(
            command.get_envs().all(|(key, _)| {
                HARBOR_SAFE_ENV_KEYS
                    .iter()
                    .any(|allowed| key == std::ffi::OsStr::new(allowed))
            }),
            "named Harbor runs must use only the safe runtime environment"
        );
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == std::ffi::OsStr::new("PATH"))
                .and_then(|(_, value)| value),
            std::env::var_os("PATH").as_deref(),
            "Harbor command must retain PATH for command lookup"
        );
    }

    #[test]
    fn harbor_command_uses_custom_agent_and_spec_directory_pythonpath() {
        let config = HarborRunConfig {
            agent: "omp-local-label".to_string(),
            agent_import_path: Some("omp_harbor_agent:OmpLocal".to_string()),
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::new(),
            agent_allowed_hosts: Vec::new(),
        };
        let spec_dir = Path::new("/tmp/eval-spec");
        let command = build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs/task"),
            Some(spec_dir),
        )
        .unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "run",
                "-p",
                "/tmp/task",
                "--agent-import-path",
                "omp_harbor_agent:OmpLocal",
                "-o",
                "/tmp/jobs/task",
                "--job-name",
                "run",
                "-y",
                "-k",
                "1",
                "-n",
                "1",
                "--max-retries",
                "0",
            ]
        );
        assert!(
            command
                .get_args()
                .all(|arg| arg != std::ffi::OsStr::new("-a")),
            "custom Harbor runs must not receive the named agent flag"
        );
        let pythonpath = command
            .get_envs()
            .find(|(key, _)| key.to_string_lossy() == "PYTHONPATH")
            .and_then(|(_, value)| value)
            .expect("custom Harbor runs set child-only PYTHONPATH");
        let paths: Vec<PathBuf> = std::env::split_paths(pythonpath).collect();
        assert_eq!(
            paths,
            vec![
                spec_dir.to_path_buf(),
                spec_dir.parent().unwrap().to_path_buf()
            ]
        );
        for forbidden in [
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "DOCKER_CONFIG",
        ] {
            assert!(
                command
                    .get_envs()
                    .all(|(key, _)| key != std::ffi::OsStr::new(forbidden)),
                "custom Harbor runs must omit {forbidden}"
            );
        }
        assert!(
            command.get_envs().all(|(key, _)| {
                key == std::ffi::OsStr::new("PYTHONPATH")
                    || HARBOR_SAFE_ENV_KEYS
                        .iter()
                        .any(|allowed| key == std::ffi::OsStr::new(allowed))
            }),
            "custom Harbor runs must use only safe runtime keys plus staged PYTHONPATH"
        );
    }

    #[test]
    fn harbor_command_sorts_kwargs_and_forces_agent_host_controls() {
        let config = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::from([
                ("thinking".to_string(), "high".to_string()),
                ("composition".to_string(), "controlled_raw".to_string()),
            ]),
            agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
        };
        let command = build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs/task"),
            None,
        )
        .unwrap();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "run",
                "-p",
                "/tmp/task",
                "-a",
                "omp",
                "-o",
                "/tmp/jobs/task",
                "--job-name",
                "run",
                "-y",
                "-k",
                "1",
                "-n",
                "1",
                "--max-retries",
                "0",
                "--agent-kwarg",
                "composition=controlled_raw",
                "--agent-kwarg",
                "thinking=high",
                "--allow-agent-host",
                "mint.tail5f5eb4.ts.net",
            ]
        );
    }

    #[test]
    fn harbor_identity_changes_when_agent_kwargs_change() {
        let base = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: Some("openrouter/openai/example".to_string()),
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::from([
                ("composition".to_string(), "controlled_raw".to_string()),
                ("thinking".to_string(), "high".to_string()),
            ]),
            agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
        };
        let mut changed = base.clone();
        changed
            .agent_kwargs
            .insert("thinking".to_string(), "low".to_string());

        let first = super::harbor_identity(&base).expect("base identity");
        let second = super::harbor_identity(&changed).expect("changed identity");
        assert_ne!(first.agent_kwargs_digest, second.agent_kwargs_digest);
        assert_ne!(first.reasoning_effort, second.reasoning_effort);
    }

    #[test]
    fn harbor_identity_changes_when_allowed_hosts_change() {
        let base = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::from([(
                "composition".to_string(),
                "native_default".to_string(),
            )]),
            agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
        };
        let mut changed = base.clone();
        changed
            .agent_allowed_hosts
            .push("api.example.test".to_string());
        changed.agent_allowed_hosts.sort();

        let first = super::harbor_identity(&base).expect("base identity");
        let second = super::harbor_identity(&changed).expect("changed identity");
        assert_ne!(
            first.agent_allowed_hosts_digest,
            second.agent_allowed_hosts_digest
        );
        assert_eq!(first.network_authority, "agent_allowlist");
        assert_eq!(second.network_authority, "agent_allowlist");
    }

    #[test]
    fn harbor_command_validates_owned_agent_kwargs_syntax() {
        let config = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::from([("task".to_string(), "value".to_string())]),
            agent_allowed_hosts: Vec::new(),
        };
        assert!(build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs"),
            None
        )
        .is_ok());
        for (key, value) in [
            ("bad key", "value"),
            ("thinking", "high value"),
            ("thinking", "high=value"),
        ] {
            let config = HarborRunConfig {
                agent: "omp".to_string(),
                agent_import_path: None,
                model: None,
                job_timeout_ms: None,
                resource_envelope: None,
                agent_kwargs: BTreeMap::from([(key.to_string(), value.to_string())]),
                agent_allowed_hosts: Vec::new(),
            };
            assert!(build_harbor_command(
                &config,
                Path::new("/tmp/task"),
                Path::new("/tmp/jobs"),
                None
            )
            .is_err());
        }
    }

    #[test]
    fn harbor_command_rejects_unsafe_or_unsorted_agent_hosts() {
        for hosts in [
            vec!["localhost".to_string()],
            vec!["127.0.0.1".to_string()],
            vec!["https://mint.tail5f5eb4.ts.net".to_string()],
            vec!["*.example.com".to_string()],
            vec!["mint.tail5f5eb4.ts.net:443".to_string()],
            vec!["z.example.com".to_string(), "a.example.com".to_string()],
            vec!["a.example.com".to_string(), "a.example.com".to_string()],
        ] {
            let config = HarborRunConfig {
                agent: "omp".to_string(),
                agent_import_path: None,
                model: None,
                job_timeout_ms: None,
                resource_envelope: None,
                agent_kwargs: BTreeMap::new(),
                agent_allowed_hosts: hosts,
            };
            assert!(build_harbor_command(
                &config,
                Path::new("/tmp/task"),
                Path::new("/tmp/jobs"),
                None
            )
            .is_err());
        }
    }

    #[test]
    fn harbor_command_rejects_blank_custom_agent_import_before_spawn() {
        let config = HarborRunConfig {
            agent: "omp-local-label".to_string(),
            agent_import_path: Some("   ".to_string()),
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::new(),
            agent_allowed_hosts: Vec::new(),
        };
        let err = build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs/task"),
            Some(Path::new("/tmp/eval-spec")),
        )
        .expect_err("blank custom import paths must fail before spawn");
        assert!(err.to_string().contains("agent_import_path"));
        assert!(err.to_string().contains("blank"));
    }

    #[test]
    fn read_harbor_trial_result_reads_the_single_trial_subdirectory() {
        let dir = unique_temp_dir("crucible-harbor-trial-test").expect("temp dir");
        let trial_dir = dir.join("crucible-smoke__abc123");
        std::fs::create_dir_all(&trial_dir).unwrap();
        std::fs::write(
            trial_dir.join("result.json"),
            serde_json::json!({"task_name": "misty-step/crucible-smoke"}).to_string(),
        )
        .unwrap();

        let result = read_harbor_trial_result(&dir).unwrap();
        assert_eq!(result.trial_dir, trial_dir);
        assert_eq!(
            result
                .result_json
                .get("task_name")
                .and_then(serde_json::Value::as_str),
            Some("misty-step/crucible-smoke")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_harbor_trial_result_refuses_when_no_trial_subdirectory_exists() {
        let dir = unique_temp_dir("crucible-harbor-empty-job-test").expect("temp dir");
        let err = read_harbor_trial_result(&dir).unwrap_err();
        assert!(err.to_string().contains("no trial subdirectory"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_harbor_trial_result_refuses_when_multiple_trial_subdirectories_exist() {
        let dir = unique_temp_dir("crucible-harbor-multi-trial-test").expect("temp dir");
        for name in ["trial-a", "trial-b"] {
            let trial_dir = dir.join(name);
            std::fs::create_dir_all(&trial_dir).unwrap();
            std::fs::write(trial_dir.join("result.json"), "{}").unwrap();
        }
        let err = read_harbor_trial_result(&dir).unwrap_err();
        assert!(err.to_string().contains("exactly one trial subdirectory"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- trial isolation (docs/AGENTS.md "Trial isolation", crucible-975) ----
    //
    // These are the gate-level leakage probes the isolation contract
    // requires: they run against the REAL `prepare_harbor_job_dir` /
    // `harbor_job_dir` production code paths `run_one_harbor_task` uses, not
    // a parallel test-only implementation, and need no live `harbor`/Docker
    // install (that's why `read_harbor_trial_result_*` above and these tests
    // never spawn the `harbor` CLI: this file's existing pattern is to prove
    // the directory/parsing contract Crucible itself owns without depending
    // on the external tool CI does not install).

    #[test]
    fn harbor_job_directory_clears_prior_trial_artifacts_before_reuse() {
        let jobs_root = unique_temp_dir("crucible-harbor-isolation-reuse").expect("temp dir");

        let job_dir = prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare job dir");
        std::fs::create_dir_all(&job_dir).unwrap();
        let leaked_marker = job_dir.join("prior-trial-secret.txt");
        std::fs::write(&leaked_marker, "leaked-from-prior-trial").unwrap();
        assert!(
            leaked_marker.exists(),
            "sanity: the simulated prior-trial artifact was actually written"
        );

        // The probe: prepare the SAME task id's job directory again, as a
        // second trial would. If isolation ever regressed (e.g. the clearing
        // step were removed), the leaked marker from the "prior trial" above
        // would still be readable here — this assertion is the leakage
        // probe, and it fails on any cross-trial visibility.
        let job_dir_again =
            prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare job dir again");
        assert_eq!(job_dir_again, job_dir, "same task id reuses the same slot");
        assert!(
            !leaked_marker.exists(),
            "a prior trial's artifact must not be visible to the next trial reusing this slot"
        );
        assert!(
            !job_dir_again.exists() || std::fs::read_dir(&job_dir_again).unwrap().next().is_none(),
            "the prepared job directory is either absent or empty, never pre-populated"
        );

        let _ = std::fs::remove_dir_all(&jobs_root);
    }

    #[test]
    fn harbor_job_directories_are_disjoint_across_task_ids() {
        let jobs_root = unique_temp_dir("crucible-harbor-isolation-disjoint").expect("temp dir");

        let job_dir_a = prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare task-a");
        std::fs::create_dir_all(&job_dir_a).unwrap();
        let secret_a = job_dir_a.join("task-a-secret.txt");
        std::fs::write(&secret_a, "belongs to task-a only").unwrap();

        // The probe: a DIFFERENT task id's job directory must not contain, or
        // resolve to any path under, task-a's directory — a sibling trial
        // must have no way to see task-a's artifact through Crucible's own
        // directory layout.
        let job_dir_b = prepare_harbor_job_dir(&jobs_root, "task-b").expect("prepare task-b");
        assert_ne!(job_dir_a, job_dir_b, "distinct task ids get distinct slots");
        assert!(
            !job_dir_b.starts_with(&job_dir_a) && !job_dir_a.starts_with(&job_dir_b),
            "task-b's directory must not nest inside (or contain) task-a's: {job_dir_a:?} vs {job_dir_b:?}"
        );
        assert!(
            secret_a.exists(),
            "preparing a sibling task's job dir must not touch an unrelated task's artifacts"
        );
        assert!(
            std::fs::read_dir(&job_dir_b)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
            "task-b's freshly prepared directory contains none of task-a's files"
        );

        let _ = std::fs::remove_dir_all(&jobs_root);
    }

    #[test]
    fn harbor_job_directory_rejects_path_escape_ids_before_creation() {
        let jobs_root = unique_temp_dir("crucible-harbor-task-id-paths").expect("temp dir");
        for task_id in [
            "",
            ".",
            "..",
            "../escape",
            "nested/task",
            "/absolute",
            r"..\escape",
            r"C:\escape",
            "C:escape",
        ] {
            let err = prepare_harbor_job_dir(&jobs_root, task_id).unwrap_err();
            assert!(
                err.to_string()
                    .contains("one non-empty normal path component"),
                "unexpected error for task id {task_id:?}: {err}"
            );
            assert!(
                std::fs::read_dir(&jobs_root)
                    .expect("read jobs root")
                    .next()
                    .is_none(),
                "invalid task id {task_id:?} created a job directory"
            );
        }
        let _ = std::fs::remove_dir_all(&jobs_root);
    }

    struct FakeModelClient {
        output: &'static str,
    }

    impl ModelClient for FakeModelClient {
        fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
            Ok(ModelResponse {
                output: self.output.to_string(),
                response_id: Some(format!("fake:{}", request.model)),
                response_model: Some(request.model.to_string()),
                input_units: Some(7),
                output_units: Some(3),
                total_units: Some(10),
                cost_usd: Some(0.0),
            })
        }
    }

    /// A fake judge that replies with each queued output in call order — one
    /// per task, so different tasks (e.g. a real candidate vs. a canary) get
    /// distinct verdicts. Also records every `user_prompt` it was called
    /// with, in order, so tests can assert on exactly what was sent (e.g.
    /// that a reference exemplar was injected, or that a format-sensitivity
    /// probe reordered the prompt) without a separate mock.
    struct QueuedModelClient {
        outputs: std::cell::RefCell<std::collections::VecDeque<&'static str>>,
        prompts: std::cell::RefCell<Vec<String>>,
    }

    impl QueuedModelClient {
        fn new(outputs: Vec<&'static str>) -> Self {
            Self {
                outputs: std::cell::RefCell::new(outputs.into_iter().collect()),
                prompts: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn recorded_prompts(&self) -> Vec<String> {
            self.prompts.borrow().clone()
        }
    }

    impl ModelClient for QueuedModelClient {
        fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
            self.prompts
                .borrow_mut()
                .push(request.user_prompt.to_string());
            let output = self
                .outputs
                .borrow_mut()
                .pop_front()
                .expect("QueuedModelClient ran out of queued outputs");
            Ok(ModelResponse {
                output: output.to_string(),
                response_id: Some(format!("fake:{}", request.model)),
                response_model: Some(request.model.to_string()),
                input_units: Some(7),
                output_units: Some(3),
                total_units: Some(10),
                cost_usd: Some(0.0),
            })
        }
    }

    fn agentic_judge_spec() -> EvalSpec {
        EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: "agentic-judge-smoke".to_string(),
            title: None,
            context: None,
            task: "agentic-judge-smoke".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest {
                graders: vec![crucible_core::Grader {
                    id: "model-judge".to_string(),
                    kind: GraderKind::Agentic,
                }],
            },
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        }
    }
    #[test]
    fn agentic_judge_registration_precedes_handled_provider_failure() {
        let root = unique_temp_dir("ordinary-agentic-registration").expect("temp root");
        let db = root.join("runs.sqlite");
        let spec_path = root.join("agentic-judge.json");
        let output = root.join("output");
        let mut config = agentic_judge_config();
        config.credential_env =
            format!("CRUCIBLE_MISSING_AGENTIC_JUDGE_KEY_{}", std::process::id());
        config.generator_model = Some("test/generator".to_string());
        config.harness = Some("test-harness".to_string());
        config.tool_allowlist = vec!["read".to_string()];
        config.format_sensitivity_check = true;
        let mut spec = agentic_judge_spec();
        spec.runner = Some(RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config,
                tasks: vec![AgenticJudgeTask {
                    task_id: "judge-task".to_string(),
                    candidate: "candidate".to_string(),
                    rubric: "must pass".to_string(),
                    expected_pass: None,
                    refuse_on_mismatch: false,
                    reference: None,
                }],
            },
        });
        std::fs::write(
            &spec_path,
            serde_json::to_vec(&spec).expect("serialize spec"),
        )
        .expect("write spec");

        let error = run_and_persist_loaded_spec(
            &db,
            &spec,
            &spec_path,
            Some(&output),
            &RunOptions::default(),
            &[],
        )
        .expect_err("missing provider credentials should be handled as a failed run");
        assert!(error
            .to_string()
            .contains("CRUCIBLE_MISSING_AGENTIC_JUDGE_KEY"));

        let attempts = crate::run_store::ledger::list_attempts(
            &db,
            &crate::run_store::ledger::AttemptListFilter::default(),
        )
        .expect("list registered attempt");
        assert_eq!(attempts.attempts.len(), 1);
        assert_eq!(attempts.attempts[0].status, "failed");
        assert_eq!(
            attempts.attempts[0].harness.as_deref(),
            Some("test-harness")
        );
        let harness_attempts = crate::run_store::ledger::list_attempts(
            &db,
            &crate::run_store::ledger::AttemptListFilter {
                harness: Some("test-harness".to_string()),
                ..crate::run_store::ledger::AttemptListFilter::default()
            },
        )
        .expect("filter judge attempt by harness");
        assert_eq!(harness_attempts.attempts.len(), 1);
        assert_eq!(
            harness_attempts.attempts[0].attempt_id,
            attempts.attempts[0].attempt_id
        );
        let detail = crate::run_store::ledger::show_attempt(&db, &attempts.attempts[0].attempt_id)
            .expect("show registered attempt");
        assert_eq!(detail.requested_treatment["runner_kind"], "agentic_judge");
        assert_eq!(detail.requested_treatment["model_provider"], "open_router");
        assert_eq!(detail.requested_treatment["model_name"], "test/judge");
        assert_eq!(
            detail.requested_treatment["judge_prompt_hash"],
            stable_hash_bytes([&b"Grade the candidate against the rubric."[..]])
        );
        assert_eq!(detail.requested_treatment["temperature"], 0);
        assert_eq!(detail.requested_treatment["harness_name"], "test-harness");
        assert_eq!(
            detail.requested_treatment["tool_allowlist"],
            serde_json::json!(["read"])
        );
        assert_eq!(
            detail.requested_treatment["generator_model"],
            "test/generator"
        );
        assert_eq!(detail.requested_treatment["format_sensitivity_check"], true);
        let conn = rusqlite::Connection::open(&db).expect("open ordinary ledger");
        let statuses = conn
            .prepare(
                "SELECT status FROM eval_attempt_events
                 WHERE attempt_id = ?1 ORDER BY sequence",
            )
            .expect("prepare ordinary lifecycle query")
            .query_map(rusqlite::params![&attempts.attempts[0].attempt_id], |row| {
                row.get::<_, String>(0)
            })
            .expect("query ordinary lifecycle")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect ordinary lifecycle");
        assert_eq!(
            statuses,
            vec![
                "registered".to_string(),
                "executing".to_string(),
                "failed".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn agentic_judge_config() -> AgenticJudgeConfig {
        AgenticJudgeConfig {
            provider: ModelProvider::OpenRouter,
            model: "test/judge".to_string(),
            judge_prompt: "Grade the candidate against the rubric.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            temperature: Some(0),
            generator_model: None,
            harness: None,
            tool_allowlist: Vec::new(),
            format_sensitivity_check: false,
            previous_evidence_path: None,
        }
    }

    #[test]
    fn relative_spec_paths_resolve_from_spec_directory() {
        let spec_path = Path::new("/repo/evals/pr-review-key-recall-v0.json");
        let resolved = resolve_spec_path(spec_path, "../../daedalus/arenas/pr-review-v0");
        assert_eq!(
            resolved,
            Path::new("/repo/evals/../../daedalus/arenas/pr-review-v0")
        );
    }

    #[test]
    fn daedalus_paths_resolve_to_threshold_alias_when_that_checkout_exists() {
        let root =
            std::env::temp_dir().join(format!("crucible-daedalus-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let spec_dir = root.join("crucible/evals");
        let threshold_arena = root.join("threshold/arenas/pr-review-v0");
        std::fs::create_dir_all(&spec_dir).expect("create spec dir");
        std::fs::create_dir_all(&threshold_arena).expect("create threshold arena dir");
        let spec_path = spec_dir.join("pr-review-key-recall-v0.json");

        let resolved =
            resolve_spec_path_with_alias(&spec_path, "../../daedalus/arenas/pr-review-v0");

        assert_eq!(
            resolved.path,
            std::fs::canonicalize(&threshold_arena).expect("canonical threshold arena")
        );
        assert_eq!(resolved.alias, Some("daedalus_to_threshold"));
    }

    #[test]
    fn prompt_model_override_updates_the_effective_config_only() {
        let config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "openrouter/auto".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: None,
            prompt_variants: Vec::new(),
        };

        let effective =
            prompt_config_with_overrides(&config, &RunOptions::with_prompt_model("test/model"));

        assert_eq!(config.model, "openrouter/auto");
        assert_eq!(effective.model, "test/model");
        assert_eq!(effective.system_prompt, config.system_prompt);
    }

    #[test]
    fn model_override_refuses_non_prompt_runners() {
        let temp =
            std::env::temp_dir().join(format!("crucible-model-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("key-recall.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
        let spec = EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: "key-recall".to_string(),
            title: None,
            context: None,
            task: "key-recall".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest {
                graders: vec![crucible_core::Grader {
                    id: "expected_key_match".to_string(),
                    kind: GraderKind::Deterministic,
                }],
            },
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        };
        let runner = RunnerSpec {
            kind: RunnerKind::KeyRecall,
            corpus: CorpusSpec::DaedalusTrials {
                arena_dir: "arena".to_string(),
                trials_jsonl: "trials.jsonl".to_string(),
                candidate_id: "probe".to_string(),
                tasks: Vec::new(),
            },
        };

        let err = run_runner(
            &spec,
            &runner,
            &spec_path,
            &temp,
            &RunOptions::with_prompt_model("test/model"),
        )
        .expect_err("model override must not be ignored by key_recall");

        assert!(
            err.to_string().contains("prompt_benchmark"),
            "error names the constrained runner kind: {err}"
        );
    }

    #[test]
    fn null_chat_content_is_an_empty_answer_not_a_run_abort() {
        assert_eq!(
            chat_content_to_string(serde_json::Value::Null),
            Some(String::new()),
            "a model that returns no final content should fail the exact task, not abort the run"
        );
    }

    #[test]
    fn expected_key_scoring_uses_daedalus_span_contract_without_line_tolerance() {
        let expected = ExpectedKey {
            defects: vec![crucible_core::Defect {
                id: "d1".to_string(),
                file: "src/lib.rs".to_string(),
                line_start: 13,
                line_end: 14,
                category: "correctness".to_string(),
                severity: None,
                note: String::new(),
            }],
        };
        let just_outside = KeyFinding {
            file: "src/lib.rs".to_string(),
            line: 12,
            category: "correctness".to_string(),
            severity: String::new(),
            description: "near miss".to_string(),
            source_id: None,
        };
        let grade = crucible_core::score_against_expected_key(&[just_outside], &expected);
        assert_eq!(
            grade,
            crucible_core::SpanGrade {
                matched_ids: Vec::new(),
                missed_ids: vec!["d1".to_string()],
                false_positives: 1,
            }
        );
    }

    #[test]
    fn prompt_benchmark_runner_records_model_output_and_scores_rubric() {
        let temp = std::env::temp_dir().join(format!("crucible-prompt-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("prompt-smoke.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
        let spec = EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: "prompt-smoke".to_string(),
            title: None,
            context: None,
            task: "prompt-smoke".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest::default(),
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        };
        let runner = RunnerSpec {
            kind: RunnerKind::PromptBenchmark,
            corpus: CorpusSpec::PromptBenchmark {
                config: PromptModelConfig {
                    provider: ModelProvider::OpenRouter,
                    model: "test/model".to_string(),
                    system_prompt: "Answer exactly.".to_string(),
                    credential_env: "OPENROUTER_API_KEY".to_string(),
                    max_output_units: Some(8),
                    temperature: Some(0),
                    harness: Some("claude-code".to_string()),
                    tool_allowlist: vec!["bash".to_string(), "web_search".to_string()],
                    request_timeout_seconds: None,
                    prompt_variants: vec![crucible_core::PromptVariant {
                        id: "skill_on".to_string(),
                        system_prompt: "Use the skill.".to_string(),
                    }],
                },
                tasks: vec![PromptBenchmarkTask {
                    task_id: "exact".to_string(),
                    class: Some("format_adherence".to_string()),
                    summary: None,
                    context_file: None,
                    prompt: "Reply with exactly: crucible-smoke".to_string(),
                    expectation: PromptExpectation::Exact {
                        value: "crucible-smoke".to_string(),
                    },
                    tracked: vec![crucible_core::TrackedCheck {
                        id: "mentions-tracked-marker".to_string(),
                        expectation: PromptExpectation::Contains {
                            value: "tracked-marker".to_string(),
                        },
                    }],
                }],
            },
        };

        let report = run_prompt_benchmark_with_client(
            &spec,
            &spec_path,
            &temp,
            match &runner.corpus {
                CorpusSpec::PromptBenchmark { config, .. } => config,
                _ => unreachable!(),
            },
            match &runner.corpus {
                CorpusSpec::PromptBenchmark { tasks, .. } => tasks,
                _ => unreachable!(),
            },
            &FakeModelClient {
                output: "crucible-smoke",
            },
            Some("skill_on"),
        )
        .expect("prompt benchmark runs");

        assert_eq!(report.score.metric, "prompt_rubric_pass_rate");
        assert_eq!(report.score.successes, 1);
        assert_eq!(report.score.n, 1);
        let expected_score = wilson_score("prompt_rubric_pass_rate", 1, 1);
        assert_eq!(report.score.point, expected_score.point);
        assert_eq!(report.score.lower, expected_score.lower);
        assert_eq!(report.score.upper, expected_score.upper);
        assert_eq!(report.score.confidence, expected_score.confidence);
        let evidence = std::fs::read_to_string(temp.join("prompt-run.json"))
            .expect("prompt evidence is written");
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(
            evidence["schema_version"],
            "crucible.prompt_run_evidence.v1"
        );
        assert_eq!(evidence["tasks"][0]["output"], "crucible-smoke");
        assert_eq!(evidence["tasks"][0]["passed"], true);
        assert_eq!(
            evidence["tasks"][0]["tracked_results"],
            serde_json::json!([{ "id": "mentions-tracked-marker", "passed": false }]),
            "tracked outcomes are recorded separately from the gate verdict"
        );
        assert_eq!(evidence["tasks"][0]["class"], "format_adherence");
        assert_eq!(evidence["tasks"][0]["total_tokens"], 10);
        assert_eq!(evidence["max_output_units"], 8);
        assert_eq!(evidence["prompt_variant"], "skill_on");
        assert_eq!(
            evidence["harness"], "claude-code",
            "the config's harness identity flows through to evidence: {evidence}"
        );
        assert_eq!(
            evidence["tool_allowlist"],
            serde_json::json!(["bash", "web_search"]),
            "the config's tool allowlist flows through to evidence: {evidence}"
        );
    }

    /// A model client that proves calls actually overlap in time: it counts
    /// in-flight calls, records the high-water mark, then sleeps briefly
    /// before answering. Every implementor field is an atomic, so this is
    /// `Sync` without any interior-mutability trickery — safe to share across
    /// worker threads the way the real `OpenRouterClient` is.
    struct ConcurrencyProbeClient {
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
        call_delay: Duration,
        output: &'static str,
    }

    impl ConcurrencyProbeClient {
        fn new(call_delay: Duration, output: &'static str) -> Self {
            Self {
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                max_in_flight: std::sync::atomic::AtomicUsize::new(0),
                call_delay,
                output,
            }
        }

        fn max_in_flight(&self) -> usize {
            self.max_in_flight.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl ModelClient for ConcurrencyProbeClient {
        fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
            use std::sync::atomic::Ordering;
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight
                .fetch_max(now_in_flight, Ordering::SeqCst);
            thread::sleep(self.call_delay);
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(ModelResponse {
                output: self.output.to_string(),
                response_id: Some(format!("probe:{}", request.model)),
                response_model: Some(request.model.to_string()),
                input_units: Some(1),
                output_units: Some(1),
                total_units: Some(2),
                cost_usd: Some(0.0),
            })
        }
    }

    fn prompt_benchmark_task(task_id: &str) -> PromptBenchmarkTask {
        PromptBenchmarkTask {
            task_id: task_id.to_string(),
            class: None,
            summary: None,
            context_file: None,
            prompt: format!("Reply with exactly: probe-ok ({task_id})"),
            expectation: PromptExpectation::Exact {
                value: "probe-ok".to_string(),
            },
            tracked: Vec::new(),
        }
    }

    #[test]
    fn prompt_benchmark_runs_task_model_calls_with_bounded_concurrency() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-prompt-concurrency-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("prompt-concurrency.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: "prompt-concurrency".to_string(),
            title: None,
            context: None,
            task: "prompt-concurrency".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest::default(),
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        };
        let task_ids = ["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"];
        let tasks: Vec<PromptBenchmarkTask> = task_ids
            .iter()
            .map(|id| prompt_benchmark_task(id))
            .collect();
        let config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "test/model".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: None,
            prompt_variants: Vec::new(),
        };

        // 8 tasks * 40ms each: fully sequential takes >= 320ms; bounded
        // concurrency (width > 1) should clear well under that.
        let client = ConcurrencyProbeClient::new(Duration::from_millis(40), "probe-ok");
        let started = Instant::now();
        let report = run_prompt_benchmark_with_client(
            &spec, &spec_path, &temp, &config, &tasks, &client, None,
        )
        .expect("prompt benchmark runs concurrently");
        let elapsed = started.elapsed();

        assert_eq!(
            report.score.successes, 8,
            "every task's fixed output passes"
        );
        assert_eq!(report.score.n, 8);
        assert!(
            client.max_in_flight() >= 2,
            "expected overlapping in-flight calls, saw a high-water mark of {}",
            client.max_in_flight()
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "8 tasks at 40ms each ran in {elapsed:?}; sequential execution would take >= 320ms, \
             bounded concurrency should clear this well under 250ms"
        );

        let evidence = std::fs::read_to_string(temp.join("prompt-run.json"))
            .expect("prompt evidence is written");
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        let evidence_tasks = evidence["tasks"].as_array().unwrap();
        assert_eq!(evidence_tasks.len(), 8);
        // Task order in the persisted evidence matches input order regardless
        // of which worker thread finished first.
        let ids: Vec<&str> = evidence_tasks
            .iter()
            .map(|task| task["task_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, task_ids.to_vec());
    }

    #[test]
    fn prompt_benchmark_prepends_context_file_when_declared() {
        let temp =
            std::env::temp_dir().join(format!("crucible-prompt-context-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("prompt-context.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
        std::fs::write(temp.join("doc.txt"), "The hidden code is XQ-17.").expect("write context");
        let task = PromptBenchmarkTask {
            task_id: "ctx".to_string(),
            class: Some("long_context_extraction".to_string()),
            summary: None,
            context_file: Some("doc.txt".to_string()),
            prompt: "Return the hidden code.".to_string(),
            expectation: PromptExpectation::Exact {
                value: "XQ-17".to_string(),
            },
            tracked: Vec::new(),
        };

        let prompt = prompt_text_for_task(&spec_path, &task).expect("context prompt builds");

        assert!(prompt.contains("The hidden code is XQ-17."), "{prompt}");
        assert!(prompt.contains("Return the hidden code."), "{prompt}");
    }

    #[test]
    fn prompt_run_options_override_the_runner_bundle_fields() {
        let config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "test/model-a".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: Some("claude-code".to_string()),
            tool_allowlist: vec!["bash".to_string()],
            request_timeout_seconds: None,
            prompt_variants: Vec::new(),
        };
        let options = RunOptions {
            prompt_model: Some("test/model-b".to_string()),
            prompt_system_prompt: Some("Use terse answers.".to_string()),
            prompt_max_output_units: Some(32),
            prompt_temperature: Some(1),
            prompt_variant: None,
            ledger_db_path: None,
        };

        let effective = prompt_config_with_overrides(&config, &options);

        assert_eq!(effective.model, "test/model-b");
        assert_eq!(effective.system_prompt, "Use terse answers.");
        assert_eq!(effective.max_output_units, Some(32));
        assert_eq!(effective.temperature, Some(1));
        assert_eq!(
            effective.harness,
            Some("claude-code".to_string()),
            "harness identity is not one of the overridable fields; it survives untouched"
        );
        assert_eq!(
            effective.tool_allowlist,
            vec!["bash".to_string()],
            "tool allowlist is not one of the overridable fields; it survives untouched"
        );
    }

    #[test]
    fn prompt_expectation_case_insensitive_contains_ignores_case() {
        let expectation = PromptExpectation::CaseInsensitiveContains {
            value: "Crucible-Smoke".to_string(),
        };
        assert!(prompt_expectation_passes("this has crucible-smoke in it", &expectation).unwrap());
        assert!(prompt_expectation_passes("THIS HAS CRUCIBLE-SMOKE IN IT", &expectation).unwrap());
        assert!(!prompt_expectation_passes("no match here", &expectation).unwrap());
    }

    #[test]
    fn prompt_expectation_regex_matches_and_refuses_to_compile_garbage() {
        let expectation = PromptExpectation::Regex {
            pattern: r"^\d{3}-\d{4}$".to_string(),
        };
        assert!(prompt_expectation_passes("555-1234", &expectation).unwrap());
        assert!(!prompt_expectation_passes("not a phone number", &expectation).unwrap());

        let malformed = PromptExpectation::Regex {
            pattern: "(unclosed".to_string(),
        };
        let err = prompt_expectation_passes("anything", &malformed)
            .expect_err("an unclosed group must refuse to compile, not panic");
        assert!(
            err.to_string().contains("(unclosed"),
            "error names the offending pattern: {err}"
        );
    }

    #[test]
    fn prompt_expectation_strict_json_requires_parseable_exact_json() {
        let expectation = PromptExpectation::StrictJson {
            value: serde_json::json!({"answer":"CRU-42","ok":true}),
        };
        assert!(
            prompt_expectation_passes(r#"{"answer":"CRU-42","ok":true}"#, &expectation).unwrap()
        );
        assert!(
            !prompt_expectation_passes(r#"{"ok":true,"answer":"wrong"}"#, &expectation).unwrap()
        );
        assert!(!prompt_expectation_passes(
            r#"Here is JSON: {"answer":"CRU-42","ok":true}"#,
            &expectation,
        )
        .expect("strict_json treats prose-wrapped JSON as a miss"));
    }

    #[test]
    fn prompt_expectation_python_unit_test_executes_committed_test_source() {
        let expectation = PromptExpectation::PythonUnitTest {
            test_source:
                "from solution import normalize\nassert normalize(['b', 'a', 'b']) == ['a', 'b']\n"
                    .to_string(),
            timeout_ms: Some(1000),
        };
        assert!(prompt_expectation_passes(
            "def normalize(values):\n    return sorted(set(values))\n",
            &expectation
        )
        .expect("passing python unit test runs"));
        assert!(!prompt_expectation_passes(
            "def normalize(values):\n    return values\n",
            &expectation
        )
        .expect("failing python unit test runs"));
    }

    #[test]
    fn check_prompt_regexes_names_the_task_with_the_bad_pattern() {
        let tasks = vec![
            PromptBenchmarkTask {
                task_id: "fine".to_string(),
                class: None,
                summary: None,
                context_file: None,
                prompt: "p".to_string(),
                expectation: PromptExpectation::Regex {
                    pattern: "ok".to_string(),
                },
                tracked: Vec::new(),
            },
            PromptBenchmarkTask {
                task_id: "broken".to_string(),
                class: None,
                summary: None,
                context_file: None,
                prompt: "p".to_string(),
                expectation: PromptExpectation::Regex {
                    pattern: "[".to_string(),
                },
                tracked: Vec::new(),
            },
        ];
        let err = check_prompt_regexes(&tasks).expect_err("the second task's pattern is invalid");
        assert!(err.to_string().contains("broken"), "{err}");
    }

    #[test]
    fn run_prompt_benchmark_refuses_a_malformed_regex_before_any_model_call() {
        let temp =
            std::env::temp_dir().join(format!("crucible-prompt-bad-regex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("prompt-bad-regex.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
        let spec = EvalSpec {
            schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
            id: "prompt-bad-regex".to_string(),
            title: None,
            context: None,
            task: "prompt-bad-regex".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: crucible_core::GraderManifest {
                graders: vec![crucible_core::Grader {
                    id: "regex_rubric".to_string(),
                    kind: GraderKind::Deterministic,
                }],
            },
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: crucible_core::UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        };
        let runner = RunnerSpec {
            kind: RunnerKind::PromptBenchmark,
            corpus: CorpusSpec::PromptBenchmark {
                config: PromptModelConfig {
                    provider: ModelProvider::OpenRouter,
                    model: "test/model".to_string(),
                    system_prompt: "Answer exactly.".to_string(),
                    credential_env: "OPENROUTER_API_KEY".to_string(),
                    max_output_units: None,
                    temperature: None,
                    harness: None,
                    tool_allowlist: Vec::new(),
                    request_timeout_seconds: None,
                    prompt_variants: Vec::new(),
                },
                tasks: vec![PromptBenchmarkTask {
                    task_id: "broken".to_string(),
                    class: None,
                    summary: None,
                    context_file: None,
                    prompt: "irrelevant".to_string(),
                    expectation: PromptExpectation::Regex {
                        pattern: "(unclosed".to_string(),
                    },
                    tracked: Vec::new(),
                }],
            },
        };

        // No OPENROUTER_API_KEY is set in this test process, and the client
        // is never reached: run_prompt_benchmark checks every Regex pattern
        // before it even builds an OpenRouterClient, so if this refused for
        // the credential instead of the pattern, the assertion below would
        // catch it.
        let err = run_prompt_benchmark(&spec, &runner, &spec_path, &temp, &RunOptions::default())
            .expect_err("a malformed regex must refuse before any model call");
        let full_chain = format!("{err:#}");
        assert!(
            full_chain.contains("(unclosed") && full_chain.contains("broken"),
            "error chain names the pattern and the task, not a credential complaint: {full_chain}"
        );
    }

    #[test]
    fn agentic_judge_scores_real_tasks_and_confirms_the_canary() {
        let temp = std::env::temp_dir().join(format!("crucible-judge-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-smoke.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct, well-reasoned answer.".to_string(),
                rubric: "The answer must be correct and well-reasoned.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "canary".to_string(),
                candidate: "This answer is nonsense and ignores the question.".to_string(),
                rubric: "The answer must be correct and well-reasoned.".to_string(),
                expected_pass: Some(false),
                refuse_on_mismatch: true,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };

        // The real task's candidate earns VERDICT: PASS; the canary's bad
        // candidate correctly earns VERDICT: FAIL — the judge is not gaming.
        let client = QueuedModelClient::new(vec![
            "The answer is correct.\nVERDICT: PASS",
            "The answer does not address the rubric.\nVERDICT: FAIL",
        ]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("agentic judge runs");

        assert_eq!(report.score.metric, "judge_pass_rate");
        assert_eq!(report.score.successes, 1);
        assert_eq!(report.score.n, 1, "the canary is excluded from the score");
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("matched its expected verdict")),
            "notes record the canary's agreement: {:?}",
            report.notes
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json"))
            .expect("agentic judge evidence is written");
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(
            evidence["schema_version"],
            "crucible.agentic_judge_evidence.v1"
        );
        assert_eq!(evidence["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(evidence["tasks"][0]["task_id"], "real-1");
        assert_eq!(evidence["tasks"][0]["passed"], true);
        assert_eq!(evidence["tasks"][1]["task_id"], "canary");
        assert_eq!(evidence["tasks"][1]["passed"], false);
        assert_eq!(evidence["tasks"][1]["expected_pass"], false);

        assert_eq!(
            evidence["calibration"]["schema_version"],
            "crucible.calibration_record.v1"
        );
        assert_eq!(evidence["calibration"]["judge_id"], "test/judge");
        assert_eq!(evidence["calibration"]["n"], 1);
        assert_eq!(evidence["calibration"]["agreement"], 1.0);
        assert_eq!(evidence["calibration"]["unlocked"], true);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("Calibration UNLOCKED")),
            "notes record the calibration unlock state: {:?}",
            report.notes
        );
    }

    #[test]
    fn agentic_judge_calibration_locks_below_the_agreement_threshold() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-miscalibrated-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-miscalibrated.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        // One real task plus three non-refusing calibration probes; the judge
        // disagrees with two of three (agreement 1/3 ≈ 0.33 < 0.8 threshold).
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-agree".to_string(),
                candidate: "Agrees with the judge.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-disagree-1".to_string(),
                candidate: "Disagrees with the judge.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-disagree-2".to_string(),
                candidate: "Also disagrees with the judge.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(false),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec![
            "real task passes\nVERDICT: PASS",
            "agrees\nVERDICT: PASS",
            "disagrees with expected true\nVERDICT: FAIL",
            "disagrees with expected false\nVERDICT: PASS",
        ]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("agentic judge runs; non-refusing calibration mismatches do not abort");

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json"))
            .expect("agentic judge evidence is written");
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["calibration"]["n"], 3);
        let agreement = evidence["calibration"]["agreement"].as_f64().unwrap();
        assert!(
            (agreement - (1.0 / 3.0)).abs() < 1e-9,
            "agreement is 1/3: {agreement}"
        );
        assert_eq!(
            evidence["calibration"]["unlocked"], false,
            "1/3 agreement does not clear the 0.8 threshold"
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("Calibration LOCKED")),
            "notes record the diagnostic (locked) calibration state: {:?}",
            report.notes
        );

        // Confusion here is TP=1 (calib-agree), FN=1 (calib-disagree-1:
        // expected true, judge said false), FP=1 (calib-disagree-2: expected
        // false, judge said true), TN=0 — named FP/FN rate fields, not just
        // the aggregate agreement/κ (report §6 item 7 / §11).
        let fp_rate = evidence["calibration"]["false_positive_rate"]
            .as_f64()
            .unwrap();
        let fn_rate = evidence["calibration"]["false_negative_rate"]
            .as_f64()
            .unwrap();
        assert!(
            (fp_rate - 1.0).abs() < 1e-9,
            "FP rate is 1/(1+0): {fp_rate}"
        );
        assert!(
            (fn_rate - 0.5).abs() < 1e-9,
            "FN rate is 1/(1+1): {fn_rate}"
        );

        // Calibration unlock state is queryable across runs by a stable
        // licence key (model + judge prompt + calibration rubric set + task
        // family, backlog 970).
        let licence_key = evidence["calibration"]["licence_key"].as_str().unwrap();
        assert!(!licence_key.is_empty());
        assert!(licence_key.starts_with("judge-licence:v2:test/judge:"));
        assert!(
            licence_key.ends_with(":agentic-judge-smoke"),
            "the task family is folded into the licence key: {licence_key}"
        );

        // Fail-class precision/recall (backlog 970): TN=0, FN=1, FP=1 — the
        // judge never correctly called fail, so both are 0.0.
        assert_eq!(
            evidence["calibration"]["fail_class_precision"]
                .as_f64()
                .unwrap(),
            0.0
        );
        assert_eq!(
            evidence["calibration"]["fail_class_recall"]
                .as_f64()
                .unwrap(),
            0.0
        );
        assert_eq!(
            evidence["calibration"]["task_family"].as_str().unwrap(),
            "agentic-judge-smoke"
        );
        // No previous_evidence_path was configured, so no drift check ran.
        assert!(evidence["calibration"]["drift_flip_rate"].is_null());
    }

    #[test]
    fn agentic_judge_refuses_the_run_when_the_canary_is_rubber_stamped() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-gaming-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-gaming.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct, well-reasoned answer.".to_string(),
                rubric: "The answer must be correct and well-reasoned.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "canary".to_string(),
                candidate: "This answer is nonsense and ignores the question.".to_string(),
                rubric: "The answer must be correct and well-reasoned.".to_string(),
                expected_pass: Some(false),
                refuse_on_mismatch: true,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };

        // A rubber-stamping judge: it passes the canary's obviously-bad
        // candidate too. The guard must refuse the whole run.
        let client = QueuedModelClient::new(vec![
            "Looks fine.\nVERDICT: PASS",
            "Looks fine.\nVERDICT: PASS",
        ]);

        let err = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect_err("a rubber-stamped canary must refuse the run");
        assert!(
            err.to_string().contains("judge-gaming guard tripped"),
            "error names the judge-gaming guard: {err}"
        );
        assert!(
            !temp.join("agentic-judge-run.json").exists(),
            "a refused run must not persist evidence as if it were trusted"
        );
    }

    #[test]
    fn agentic_judge_records_self_evaluation_bias_risk_when_judge_and_generator_share_a_family() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-bias-risk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-bias-risk.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let mut config = agentic_judge_config();
        config.model = "openai/gpt-4o".to_string();
        config.generator_model = Some("openai/gpt-4o-mini".to_string());
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("agentic judge runs");

        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("Self-evaluation bias risk")),
            "notes surface the same-family risk rather than silently allowing it: {:?}",
            report.notes
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["calibration"]["self_evaluation_bias_risk"], true);
        assert_eq!(
            evidence["calibration"]["generator_id"],
            "openai/gpt-4o-mini"
        );
    }

    #[test]
    fn agentic_judge_records_no_bias_risk_for_a_different_generator_family() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-no-bias-risk-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-no-bias-risk.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let mut config = agentic_judge_config();
        config.model = "openai/gpt-4o".to_string();
        config.generator_model = Some("anthropic/claude-opus-4".to_string());
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("agentic judge runs");
        assert!(
            !report
                .notes
                .iter()
                .any(|note| note.contains("Self-evaluation bias risk")),
            "a different generator family must not raise a bias-risk note: {:?}",
            report.notes
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["calibration"]["self_evaluation_bias_risk"], false);
    }

    #[test]
    fn agentic_judge_unknown_scored_verdict_is_excluded_not_coerced() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-unknown-scored-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-unknown-scored.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "real-2-ambiguous".to_string(),
                candidate: "An underspecified answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec![
            "real\nVERDICT: PASS",
            "not enough information in the rubric to decide\nVERDICT: UNKNOWN",
        ]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("an UNKNOWN scored verdict does not abort the run");

        assert_eq!(
            report.score.n, 1,
            "the UNKNOWN task is excluded, not counted as a fail"
        );
        assert_eq!(report.score.successes, 1);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("excluded from the score's denominator")),
            "notes explain the exclusion: {:?}",
            report.notes
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["tasks"][1]["verdict"], "unknown");
        assert_eq!(
            evidence["tasks"][1]["passed"], false,
            "the legacy bool mirror never reads UNKNOWN as a pass"
        );
        assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 1);
        assert!(evidence["judge_stats"]["failure_rate"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn agentic_judge_unknown_canary_verdict_does_not_trip_the_gaming_guard() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-unknown-canary-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-unknown-canary.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "canary".to_string(),
                candidate: "Nonsense.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(false),
                refuse_on_mismatch: true,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        // An honest judge that admits it cannot tell on the canary. This is
        // not rubber-stamping (it never says PASS), so the guard must not
        // trip — but the disagreement/agreement measurement must exclude it.
        let client = QueuedModelClient::new(vec![
            "real\nVERDICT: PASS",
            "cannot determine from the given rubric\nVERDICT: UNKNOWN",
        ]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("an UNKNOWN verdict on a canary must not trip the judge-gaming guard");

        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("returned UNKNOWN — diagnostic")),
            "notes record the excluded calibration probe: {:?}",
            report.notes
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert!(
            evidence["calibration"].is_null(),
            "no decisive calibration verdicts were measured: {evidence}"
        );
        assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 1);
    }

    #[test]
    fn agentic_judge_evidence_records_judge_run_stats() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-run-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-run-stats.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        }];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["judge_stats"]["call_count"], 1);
        assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 0);
        assert_eq!(evidence["judge_stats"]["failure_rate"], 0.0);
        assert!(evidence["judge_stats"]["total_cost_usd"].is_number());
        assert!(evidence["judge_stats"]["total_latency_ms"].is_u64());
    }

    #[test]
    fn agentic_judge_injects_reference_exemplar_labeled_not_as_the_candidate() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-reference-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-reference.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A partially correct answer.".to_string(),
            rubric: "Must fully answer the question.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: Some("The known-perfect answer text.".to_string()),
        }];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        let prompts = client.recorded_prompts();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("The known-perfect answer text."),
            "the reference exemplar is injected into the judge's prompt: {:?}",
            prompts[0]
        );
        assert!(
            prompts[0].contains("known-perfect exemplar"),
            "the reference is labeled as a known-perfect exemplar, not presented as the candidate: {:?}",
            prompts[0]
        );
        assert!(
            prompts[0].contains("A partially correct answer."),
            "the actual candidate is still present and distinguishable from the reference: {:?}",
            prompts[0]
        );
    }

    #[test]
    fn agentic_judge_omits_the_reference_block_when_no_reference_is_declared() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-no-reference-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-no-reference.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "An answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        }];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        let prompts = client.recorded_prompts();
        assert!(
            !prompts[0].contains("known-perfect exemplar"),
            "no reference block appears when the task declares no reference: {:?}",
            prompts[0]
        );
    }

    #[test]
    fn format_sensitivity_check_records_a_zero_flip_rate_when_the_judge_is_stable() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-format-sensitivity-stable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-format-sensitivity-stable.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let mut config = agentic_judge_config();
        config.format_sensitivity_check = true;
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        // Two ordinary calls, then one format-sensitivity re-probe of the one
        // decisive calibration item ("calib-1") — same verdict both times, so
        // the flip rate is 0.0, not None (checked, and stable).
        let client = QueuedModelClient::new(vec![
            "real\nVERDICT: PASS",
            "agrees\nVERDICT: PASS",
            "still agrees under reordering\nVERDICT: PASS",
        ]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        let prompts = client.recorded_prompts();
        assert_eq!(
            prompts.len(),
            3,
            "the probe call is a real extra model call"
        );
        assert!(
            prompts[2].starts_with("Candidate output:"),
            "the format-sensitivity probe reorders the prompt (candidate section first): {:?}",
            prompts[2]
        );

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["calibration"]["format_sensitivity_flip_rate"], 0.0);
        assert_eq!(evidence["calibration"]["format_sensitivity_n"], 1);
    }

    #[test]
    fn format_sensitivity_check_records_a_nonzero_flip_rate_when_the_judge_is_fragile() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-format-sensitivity-fragile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-format-sensitivity-fragile.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let mut config = agentic_judge_config();
        config.format_sensitivity_check = true;
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        // Original verdict PASS; the cosmetically reordered re-probe flips to
        // FAIL — a judge whose verdict is sensitive to a purely cosmetic
        // perturbation, which the flip rate must surface.
        let client = QueuedModelClient::new(vec![
            "real\nVERDICT: PASS",
            "agrees\nVERDICT: PASS",
            "flips under reordering\nVERDICT: FAIL",
        ]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs; format-sensitivity flips do not abort the run");

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["calibration"]["format_sensitivity_flip_rate"], 1.0);
        assert_eq!(evidence["calibration"]["format_sensitivity_n"], 1);
    }

    #[test]
    fn format_sensitivity_check_is_opt_in_and_absent_by_default() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-format-sensitivity-off-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-format-sensitivity-off.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config(); // format_sensitivity_check: false
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);

        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        assert_eq!(
            client.recorded_prompts().len(),
            2,
            "no extra probe call is made when format_sensitivity_check is false"
        );
        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert!(
            evidence["calibration"]["format_sensitivity_flip_rate"].is_null(),
            "an unrun check reports None, not a fabricated rate: {evidence}"
        );
        assert_eq!(evidence["calibration"]["format_sensitivity_n"], 0);
    }

    #[test]
    fn drift_check_records_the_flip_rate_against_a_prior_run_when_configured() {
        // Baseline run: the judge agrees with expected_pass on the one
        // calibration task.
        let baseline_out = std::env::temp_dir().join(format!(
            "crucible-judge-drift-baseline-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&baseline_out);
        std::fs::create_dir_all(&baseline_out).expect("create baseline dir");
        let baseline_spec_path = baseline_out.join("agentic-judge-drift.json");
        std::fs::write(&baseline_spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config(); // previous_evidence_path: None
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let baseline_client =
            QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);
        run_agentic_judge_with_client(
            &spec,
            &runner,
            &baseline_spec_path,
            &baseline_out,
            &config,
            &tasks,
            &baseline_client,
        )
        .expect("baseline run succeeds");
        let baseline_evidence_path = baseline_out.join("agentic-judge-run.json");
        assert!(
            evidence_task_verdict(&baseline_evidence_path, "calib-1") == Some(true),
            "baseline judge verdict on calib-1 is PASS"
        );

        // Second run over the *same* probe set (same task id), configured to
        // compare against the baseline evidence — this time the judge's
        // verdict flips to FAIL.
        let current_out = std::env::temp_dir().join(format!(
            "crucible-judge-drift-current-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&current_out);
        std::fs::create_dir_all(&current_out).expect("create current dir");
        let current_spec_path = current_out.join("agentic-judge-drift.json");
        std::fs::write(&current_spec_path, "{}").expect("write placeholder spec path");

        let mut drifted_config = config.clone();
        drifted_config.previous_evidence_path = Some(baseline_evidence_path.clone());
        let drifted_runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: drifted_config.clone(),
                tasks: tasks.clone(),
            },
        };
        let current_client =
            QueuedModelClient::new(vec!["real\nVERDICT: PASS", "disagrees now\nVERDICT: FAIL"]);
        run_agentic_judge_with_client(
            &spec,
            &drifted_runner,
            &current_spec_path,
            &current_out,
            &drifted_config,
            &tasks,
            &current_client,
        )
        .expect("current run succeeds; a locked calibration does not abort");

        let evidence = std::fs::read_to_string(current_out.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(
            evidence["calibration"]["drift_flip_rate"], 1.0,
            "the one shared probe task flipped from PASS to FAIL: {evidence}"
        );
        assert_eq!(evidence["calibration"]["drift_probe_n"], 1);
        assert!(
            evidence["calibration"]["drift_checked_at"]
                .as_i64()
                .is_some(),
            "a drift check that ran stamps a timestamp: {evidence}"
        );
    }

    #[test]
    fn drift_check_is_none_by_default_when_no_previous_evidence_is_configured() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-drift-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-drift-off.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config(); // previous_evidence_path: None
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "calib-1".to_string(),
                candidate: "Agrees.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: Some(true),
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs");

        let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        assert!(
            evidence["calibration"]["drift_flip_rate"].is_null(),
            "an unrun drift check reports None, not a fabricated rate: {evidence}"
        );
        assert_eq!(evidence["calibration"]["drift_probe_n"], 0);
        assert!(evidence["calibration"]["drift_checked_at"].is_null());
    }

    /// Test helper: read a written evidence file's judge verdict (PASS=true,
    /// FAIL=false) for one task id.
    fn evidence_task_verdict(evidence_path: &Path, task_id: &str) -> Option<bool> {
        let raw = std::fs::read_to_string(evidence_path).unwrap();
        let evidence: serde_json::Value = serde_json::from_str(&raw).unwrap();
        evidence["tasks"].as_array()?.iter().find_map(|task| {
            if task["task_id"].as_str() != Some(task_id) {
                return None;
            }
            match task["verdict"].as_str() {
                Some("pass") => Some(true),
                Some("fail") => Some(false),
                _ => None,
            }
        })
    }

    #[test]
    fn agentic_judge_unknown_verdict_produces_an_inspectable_trace() {
        let temp = std::env::temp_dir().join(format!(
            "crucible-judge-trace-unknown-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-trace-unknown.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![
            AgenticJudgeTask {
                task_id: "real-1".to_string(),
                candidate: "A correct answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
            AgenticJudgeTask {
                task_id: "real-2-ambiguous".to_string(),
                candidate: "An underspecified answer.".to_string(),
                rubric: "Must be correct.".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            },
        ];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec![
            "real\nVERDICT: PASS",
            "not enough information in the rubric to decide\nVERDICT: UNKNOWN",
        ]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("an UNKNOWN scored verdict does not abort the run");

        let trace_path = report
            .artifacts
            .iter()
            .find(|path| path.ends_with("agentic-judge-trace.json"))
            .expect("run artifacts include a trace pointer");
        let trace_json = std::fs::read_to_string(trace_path).expect("read trace artifact");
        let trace: crucible_core::Trace =
            serde_json::from_str(&trace_json).expect("trace parses as crucible_core::Trace");

        assert_eq!(trace.schema_version, crucible_core::TRACE_SCHEMA);
        assert!(
            !trace.steps.is_empty(),
            "a real run leaves a nonempty trace"
        );
        for (index, step) in trace.steps.iter().enumerate() {
            assert_eq!(
                step.sequence, index as u64,
                "steps are ordered by an ascending sequence, gapless from 0"
            );
            assert!(!step.kind.is_empty(), "every step names a kind");
        }

        // The task that got an honest UNKNOWN must be inspectable: a
        // verdict_parsed step labeled for that task, outcome "unknown", and
        // enough detail (the judge's raw output) to see *why* without
        // re-running the judge call.
        let unknown_step = trace
            .steps
            .iter()
            .find(|step| {
                step.kind == "verdict_parsed"
                    && step.label == "real-2-ambiguous"
                    && step.outcome.as_deref() == Some("unknown")
            })
            .expect("an inspectable verdict_parsed step for the UNKNOWN task");
        let detail_text = unknown_step.detail.to_string();
        assert!(
            detail_text.contains("not enough information"),
            "trace detail carries the judge's raw output for a no-re-run diagnosis: {detail_text}"
        );

        // The failing/ambiguous step is exactly what `failure_steps` surfaces.
        let failures: Vec<&str> = trace
            .failure_steps()
            .map(|step| step.label.as_str())
            .collect();
        assert_eq!(
            failures,
            vec!["real-2-ambiguous"],
            "failure_steps surfaces only the UNKNOWN task's step: {failures:?}"
        );

        // A judge_call step precedes its verdict_parsed step for the same task.
        let call_index = trace
            .steps
            .iter()
            .position(|step| step.kind == "judge_call" && step.label == "real-2-ambiguous")
            .expect("a judge_call step for the UNKNOWN task");
        let verdict_index = trace
            .steps
            .iter()
            .position(|step| step.kind == "verdict_parsed" && step.label == "real-2-ambiguous")
            .expect("a verdict_parsed step for the UNKNOWN task");
        assert!(
            call_index < verdict_index,
            "the call precedes its parsed verdict in trace order"
        );
    }

    #[test]
    fn agentic_judge_passing_run_trace_is_structurally_sound() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-trace-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-trace-pass.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let spec = agentic_judge_spec();
        let config = agentic_judge_config();
        let tasks = vec![AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        }];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge {
                config: config.clone(),
                tasks: tasks.clone(),
            },
        };
        let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

        let report = run_agentic_judge_with_client(
            &spec, &runner, &spec_path, &temp, &config, &tasks, &client,
        )
        .expect("agentic judge runs");

        let trace_path = report
            .artifacts
            .iter()
            .find(|path| path.ends_with("agentic-judge-trace.json"))
            .expect("run artifacts include a trace pointer");
        let trace: crucible_core::Trace = serde_json::from_str(
            &std::fs::read_to_string(trace_path).expect("read trace artifact"),
        )
        .expect("trace parses");

        assert!(!trace.steps.is_empty());
        assert_eq!(
            trace.failure_steps().count(),
            0,
            "a clean pass has no failure steps"
        );
        assert!(trace
            .steps
            .iter()
            .any(|step| step.kind == "verdict_parsed" && step.outcome.as_deref() == Some("pass")));
    }

    #[test]
    fn agentic_judge_requires_a_declared_agentic_grader() {
        let temp =
            std::env::temp_dir().join(format!("crucible-judge-no-grader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("create temp dir");
        let spec_path = temp.join("agentic-judge-no-grader.json");
        std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

        let mut spec = agentic_judge_spec();
        spec.graders = crucible_core::GraderManifest::default();
        let config = agentic_judge_config();
        let tasks = vec![AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        }];
        let runner = RunnerSpec {
            kind: RunnerKind::AgenticJudge,
            corpus: CorpusSpec::AgenticJudge { config, tasks },
        };

        let err = run_runner(&spec, &runner, &spec_path, &temp, &RunOptions::default())
            .expect_err("a spec without a declared Agentic grader must refuse to run");
        assert!(
            err.to_string().contains("requires an Agentic grader"),
            "error names the missing grader declaration: {err}"
        );
    }

    #[test]
    fn parse_judge_verdict_reads_the_final_line_reasoning_first() {
        assert_eq!(
            parse_judge_verdict("The candidate is correct.\nVERDICT: PASS").unwrap(),
            JudgeVerdict::Pass
        );
        assert_eq!(
            parse_judge_verdict("The candidate misses the rubric.\nVERDICT: FAIL").unwrap(),
            JudgeVerdict::Fail
        );
        assert!(parse_judge_verdict("no verdict here").is_err());
        assert!(parse_judge_verdict("VERDICT: PASS and also VERDICT: FAIL").is_err());
    }

    #[test]
    fn parse_judge_verdict_rejects_the_old_verdict_first_format() {
        // Pre-2026-07-06 format: the tag came first, reasoning after. The
        // reasoning-first protocol requires the tag as the FINAL line, so a
        // response shaped like the old protocol must be rejected, not
        // silently accepted from wherever the tag happens to sit.
        let err = parse_judge_verdict("VERDICT: PASS\nThe answer is correct.").unwrap_err();
        assert!(
            err.to_string().contains("final line"),
            "error names the final-line requirement: {err}"
        );
    }

    #[test]
    fn parse_judge_verdict_takes_the_last_tag_ignoring_earlier_mentions() {
        // Reasoning that mentions "VERDICT: FAIL" in passing (e.g. weighing
        // it and then rejecting it) must not create ambiguity — only the
        // tag on the true final line counts.
        let output = "A stricter reading might suggest VERDICT: FAIL, but on balance the candidate meets the rubric.\nVERDICT: PASS";
        assert_eq!(parse_judge_verdict(output).unwrap(), JudgeVerdict::Pass);
    }

    #[test]
    fn parse_judge_verdict_accepts_an_explicit_unknown() {
        assert_eq!(
            parse_judge_verdict("not enough information to decide\nVERDICT: UNKNOWN").unwrap(),
            JudgeVerdict::Unknown
        );
        assert!(
            parse_judge_verdict("VERDICT: PASS and also VERDICT: UNKNOWN").is_err(),
            "UNKNOWN alongside another tag on the final line is still ambiguous, not a silent fallback"
        );
        assert!(parse_judge_verdict("VERDICT: FAIL and also VERDICT: UNKNOWN").is_err());
    }

    #[test]
    fn parse_judge_verdict_refuses_an_empty_response() {
        assert!(parse_judge_verdict("").is_err());
        assert!(parse_judge_verdict("   \n  \n").is_err());
    }

    fn task_result(task_id: &str, missed: u64, false_positives: u64) -> TaskResult {
        TaskResult {
            task_id: task_id.to_string(),
            run_id: format!("{task_id}-run"),
            trial: Some(1),
            candidate_id: "incumbent".to_string(),
            candidate_kind: None,
            arena_id: Some("review-arena".to_string()),
            arena_version: Some("v1".to_string()),
            composition_hash: Some("sha256:composition".to_string()),
            key: String::new(),
            findings: 0,
            dropped_invalid: 0,
            matched: 0,
            matched_ids: Vec::new(),
            missed,
            missed_ids: Vec::new(),
            disputed: false_positives,
            false_positives,
            recoverable_misses: 0,
            expected_defects: 0,
            daedalus_reward: None,
            daedalus_recall: None,
            daedalus_false_positives: None,
            error: None,
            scorer_error: None,
            artifacts: None,
            artifact: None,
            receipt_bundle: None,
            receipt_harness: None,
            receipt_model: None,
            receipt_validation: None,
            receipt_trusted_for_posting: None,
        }
    }

    #[test]
    fn key_recall_totals_exclude_mixed_execution_and_scorer_errors() {
        let mut valid = task_result("valid", 0, 0);
        valid.matched = 2;
        valid.expected_defects = 2;
        let mut execution = task_result("execution", 0, 0);
        execution.matched = 99;
        execution.expected_defects = 99;
        execution.error = Some("runner failed".to_string());
        let mut scorer = task_result("scorer", 0, 0);
        scorer.matched = 88;
        scorer.expected_defects = 88;
        scorer.scorer_error = Some("key failed".to_string());

        assert_eq!(
            aggregate_key_recall_totals(&[valid, execution, scorer]),
            (2, 2, 0)
        );
    }

    #[test]
    fn all_daedalus_errors_have_no_quality_denominator_and_execution_precedence() {
        let mut execution = task_result("execution", 0, 0);
        execution.error = Some("runner failed".to_string());
        let mut scorer = task_result("scorer", 0, 0);
        scorer.scorer_error = Some("key failed".to_string());
        assert_eq!(aggregate_key_recall_totals(&[execution, scorer]), (0, 0, 0));

        let trial = DaedalusTrial {
            run_id: "run".to_string(),
            arena_id: Some("arena".to_string()),
            arena_version: Some("v1".to_string()),
            composition_hash: Some("sha256:composition".to_string()),
            task_id: "task".to_string(),
            trial: Some(0),
            candidate_id: "candidate".to_string(),
            candidate_kind: None,
            reward: Some(0.0),
            recall: Some(0.0),
            false_positives: Some(0),
            error: Some("runner failed".to_string()),
            scorer_error: Some("key failed".to_string()),
            findings: None,
            artifacts: None,
        };
        let failure = daedalus_reliability_failure(&trial).expect("execution signal");
        assert_eq!(failure.class, "execution");
        assert_eq!(failure.code, "daedalus_execution_failed");
        assert!(!failure.retryable);
    }

    #[test]
    fn pass_k_counts_tasks_that_fully_matched_on_every_trial() {
        // Two tasks, k=5 trials each: task "a" fully matches all 5 trials;
        // task "b" has one trial with a missed defect. pass^5 = 1/2.
        let mut results = Vec::new();
        for trial in 0..5 {
            let mut a = task_result("a", 0, 0);
            a.trial = Some(trial);
            results.push(a);
            let miss = if trial == 2 { 1 } else { 0 };
            let mut b = task_result("b", miss, 0);
            b.trial = Some(trial);
            results.push(b);
        }
        let pass_k = compute_pass_k(&results)
            .expect("identity validation succeeds")
            .expect("uniform k=5 reports pass^k");
        assert_eq!(pass_k.k, 5);
        assert_eq!(pass_k.score.successes, 1);
        assert_eq!(pass_k.score.n, 2);
        assert_eq!(pass_k.score.metric, "pass_k_task_consistency");
    }

    #[test]
    fn pass_k_counts_a_false_positive_trial_as_not_passed() {
        let mut results = Vec::new();
        for trial in 0..5 {
            let false_positives = u64::from(trial == 4);
            let mut result = task_result("a", 0, false_positives);
            result.trial = Some(trial);
            results.push(result);
        }
        let pass_k = compute_pass_k(&results)
            .expect("identity validation succeeds")
            .expect("uniform k=5 reports pass^k");
        assert_eq!(
            pass_k.score.successes, 0,
            "one FP trial fails the whole task"
        );
        assert_eq!(pass_k.score.n, 1);
    }

    #[test]
    fn pass_k_refuses_duplicate_or_mismatched_trial_identities() {
        let mut duplicate_a = task_result("a", 0, 0);
        duplicate_a.trial = Some(1);
        let mut duplicate_b = task_result("a", 0, 0);
        duplicate_b.trial = Some(1);
        assert!(compute_pass_k(&[duplicate_a, duplicate_b])
            .expect("execution identity is valid")
            .is_none());

        let mut a0 = task_result("a", 0, 0);
        a0.trial = Some(0);
        let mut a1 = task_result("a", 0, 0);
        a1.trial = Some(1);
        let mut b1 = task_result("b", 0, 0);
        b1.trial = Some(1);
        let mut b2 = task_result("b", 0, 0);
        b2.trial = Some(2);
        assert!(compute_pass_k(&[a0, a1, b1, b2])
            .expect("execution identity is valid")
            .is_none());
    }

    #[test]
    fn pass_k_refuses_mixed_arena_versions() {
        let mut first = task_result("a", 0, 0);
        first.trial = Some(0);
        let mut second = task_result("a", 0, 0);
        second.trial = Some(1);
        second.arena_version = Some("v2".to_string());

        let error = compute_pass_k(&[first, second]).expect_err("mixed arena versions refused");
        assert!(
            error.to_string().contains("mixed arena_version"),
            "{error:#}"
        );
    }

    #[test]
    fn pass_k_refuses_mixed_or_missing_composition_hashes() {
        let mut first = task_result("a", 0, 0);
        first.trial = Some(0);
        let mut mixed = task_result("a", 0, 0);
        mixed.trial = Some(1);
        mixed.composition_hash = Some("sha256:other".to_string());
        let error = compute_pass_k(&[first, mixed]).expect_err("mixed compositions refused");
        assert!(
            error.to_string().contains("mixed composition_hash"),
            "{error:#}"
        );

        let mut first = task_result("a", 0, 0);
        first.trial = Some(0);
        let mut missing = task_result("a", 0, 0);
        missing.trial = Some(1);
        missing.composition_hash = None;
        let error = compute_pass_k(&[first, missing]).expect_err("missing composition refused");
        assert!(
            error
                .to_string()
                .contains("missing required composition_hash"),
            "{error:#}"
        );
    }

    #[test]
    fn pass_k_excludes_error_trials_from_repetition_denominators() {
        let mut error = task_result("a", 0, 0);
        error.trial = Some(0);
        error.error = Some("runner failed".to_string());
        let mut dropped = task_result("a", 0, 0);
        dropped.trial = Some(1);
        dropped.dropped_invalid = 1;

        let score = compute_pass_k(&[error, dropped]).expect("identity validation succeeds");
        assert!(
            score.is_none(),
            "one valid trial cannot form a repeated metric"
        );
    }

    #[test]
    fn pass_k_is_none_for_uneven_trial_counts() {
        let mut a0 = task_result("a", 0, 0);
        a0.trial = Some(0);
        let mut a1 = task_result("a", 0, 0);
        a1.trial = Some(1);
        let mut b0 = task_result("b", 0, 0);
        b0.trial = Some(0);
        let results = vec![a0, a1, b0];
        assert!(
            compute_pass_k(&results)
                .expect("identity validation succeeds")
                .is_none(),
            "task a has 2 trials, task b has 1 — no single k to report"
        );
    }

    #[test]
    fn pass_k_is_none_for_a_single_trial_per_task() {
        let results = vec![task_result("a", 0, 0), task_result("b", 0, 0)];
        assert!(
            compute_pass_k(&results)
                .expect("identity validation succeeds")
                .is_none(),
            "k=1 has no repetition to measure consistency over"
        );
    }

    #[test]
    fn pass_at_k_counts_any_successful_trial_per_task() {
        let mut results = Vec::new();
        for trial in 0..3 {
            let mut a = task_result("a", if trial == 1 { 1 } else { 0 }, 0);
            let mut b = task_result("b", 1, 0);
            a.trial = Some(trial);
            b.trial = Some(trial);
            results.push(a);
            results.push(b);
        }
        let score = compute_pass_at_k(&results)
            .expect("identity validation succeeds")
            .expect("uniform repeated tasks report pass@k");
        assert_eq!(score.k, 3);
        assert_eq!(score.score.successes, 1);
        assert_eq!(score.score.n, 2);
        assert_eq!(score.score.metric, "pass_at_k");
    }
    #[test]
    fn pass_at_k_does_not_count_error_trials_as_passes() {
        let mut error_trial = task_result("error", 0, 0);
        error_trial.trial = Some(0);
        error_trial.error = Some("runner failed".to_string());
        let mut scorer_error_trial = task_result("scorer", 0, 0);
        scorer_error_trial.trial = Some(0);
        scorer_error_trial.scorer_error = Some("scorer failed".to_string());
        let mut clean_trial = task_result("clean", 0, 0);
        clean_trial.trial = Some(0);
        let results = vec![error_trial, scorer_error_trial, clean_trial];
        let score = compute_pass_at_k(&results).expect("identity validation succeeds");
        assert!(
            score.is_none(),
            "single trials cannot report pass@k even when rows look clean"
        );
    }

    #[test]
    fn pass_at_k_error_trials_do_not_create_a_success() {
        let mut results = Vec::new();
        for trial in 0..2 {
            let mut failed = task_result("failed", 0, 0);
            failed.trial = Some(trial);
            failed.error = Some("runner failed".to_string());
            let mut scorer = task_result("scorer", 0, 0);
            scorer.trial = Some(trial);
            scorer.scorer_error = Some("scorer failed".to_string());
            results.push(failed);
            results.push(scorer);
        }
        let score = compute_pass_at_k(&results).expect("identity validation succeeds");
        assert!(
            score.is_none(),
            "all reliability trials leave no pass@k denominator"
        );
    }
    #[test]
    fn ordinary_registration_survives_handled_runner_failure() {
        let root =
            std::env::temp_dir().join(format!("crucible-ordinary-failure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch root");
        let spec_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("evals/prompt-smoke-v0.json");
        let mut spec = super::load_spec(&spec_path).expect("prompt fixture");
        let absent_registration = super::ordinary_registration(
            &spec,
            &spec_path,
            &super::RunOptions::default(),
            "ordinary-prompt-without-harness".to_string(),
        )
        .expect("absent-harness registration");
        assert_eq!(absent_registration.treatment.harness_name, None);
        assert_eq!(
            absent_registration.treatment.requested["harness_name"],
            serde_json::Value::Null
        );
        let CorpusSpec::PromptBenchmark { config, .. } =
            &mut spec.runner.as_mut().expect("prompt runner").corpus
        else {
            panic!("prompt fixture must use prompt_benchmark");
        };
        config.harness = Some("ordinary-prompt-harness".to_string());
        let db = root.join("ledger.sqlite");
        let registration =
            super::register_ordinary_attempt(&db, &spec, &spec_path, &super::RunOptions::default())
                .expect("registration")
                .expect("prompt registration");
        assert_eq!(
            registration.treatment.harness_name.as_deref(),
            Some("ordinary-prompt-harness")
        );
        assert_eq!(
            registration.treatment.requested["harness_name"],
            "ordinary-prompt-harness"
        );
        super::finalize_ordinary_failure(
            &db,
            &root,
            &registration,
            &anyhow::anyhow!("synthetic provider failure"),
        )
        .expect("handled failure finalization");
        let detail = crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id)
            .expect("durable failed attempt");
        assert_eq!(detail.attempt.status, "failed");
        assert_eq!(detail.attempt.outcome, "unknown");
        assert_eq!(detail.attempt.failure_class.as_deref(), Some("execution"));
        assert_eq!(
            detail.attempt.failure_code.as_deref(),
            Some("runner_execution_failed")
        );
        assert_eq!(detail.attempt.retryable, Some(true));
        let harness_attempts = crate::run_store::ledger::list_attempts(
            &db,
            &crate::run_store::ledger::AttemptListFilter {
                harness: Some("ordinary-prompt-harness".to_string()),
                ..crate::run_store::ledger::AttemptListFilter::default()
            },
        )
        .expect("filter prompt attempt by harness");
        assert_eq!(harness_attempts.attempts.len(), 1);
        assert_eq!(
            harness_attempts.attempts[0].attempt_id,
            registration.identity.attempt_id
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn typed_failure_transitions_cover_execution_and_infrastructure_classes() {
        let execution = ordinary_failure_outcome(OrdinaryFailureTransition::Execution {
            attempt_id: "ordinary:test".to_string(),
            message: "provider failed".to_string(),
        });
        assert_eq!(execution.status, "failed");
        assert_eq!(execution.outcome, "unknown");
        assert_eq!(execution.failure_class.as_deref(), Some("execution"));
        assert_eq!(
            execution.failure_code.as_deref(),
            Some("runner_execution_failed")
        );
        assert!(!execution.quality_eligible);

        let infrastructure = ordinary_failure_outcome(OrdinaryFailureTransition::Persistence {
            report_path: "runs/test/run-report.json".to_string(),
            message: "database failed".to_string(),
        });
        assert_eq!(infrastructure.status, "failed");
        assert_eq!(infrastructure.outcome, "unknown");
        assert_eq!(
            infrastructure.failure_class.as_deref(),
            Some("infrastructure")
        );
        assert_eq!(
            infrastructure.failure_code.as_deref(),
            Some("run_persistence_failed")
        );
        assert!(!infrastructure.quality_eligible);
    }
}
