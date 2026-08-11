//! Declared `EvalSpec` execution for the first real benchmark surface.
//!
//! This is intentionally narrower than a general runner framework. It executes
//! the first load-bearing spec shape Crucible needs now: key recall over
//! Daedalus PR-review `trials.jsonl` corpora and fresh Cerberus review artifacts
//! handed off with receipt bundles. New runner families should earn their own
//! explicit branch in the spec schema and here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::BufRead;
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
mod attempt_lease;
mod harbor_ledger;
mod harbor_runner;
mod judge_runner;
mod ordinary_ledger;
#[cfg(test)]
use harbor_runner::run_harbor_task;
use harbor_runner::run_harbor_task_with_selection;
#[cfg(test)]
use harbor_runner::{
    build_harbor_command, prepare_harbor_job_dir, read_harbor_trial_result,
    require_harbor_mount_under_home, truncate_for_summary, HARBOR_SAFE_ENV_KEYS,
};
use judge_runner::run_agentic_judge;
#[cfg(test)]
use judge_runner::{parse_judge_verdict, run_agentic_judge_with_client, JudgeVerdict};
pub(crate) use ordinary_ledger::run_and_persist_loaded_spec;
#[cfg(test)]
pub(crate) use ordinary_ledger::{finalize_ordinary_failure, register_ordinary_attempt};
#[cfg(test)]
use ordinary_ledger::{ordinary_failure_outcome, ordinary_registration, OrdinaryFailureTransition};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RunOptions {
    pub prompt_model: Option<String>,
    pub prompt_system_prompt: Option<String>,
    pub prompt_max_output_units: Option<u32>,
    pub prompt_temperature: Option<u32>,
    /// Named prompt variant selected by a matrix run; persisted in evidence.
    pub prompt_variant: Option<String>,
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
}

#[derive(Debug)]
struct ExecutionResult<T> {
    report: T,
    ordinary_outcome: Option<OrdinarySourceOutcome>,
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
) -> OrdinaryUsage {
    let mut usage = OrdinaryUsage::default();
    for (input, output, cost, latency) in calls {
        if let Some(input) = input {
            usage.input_tokens = Some(usage.input_tokens.unwrap_or(0u64).saturating_add(input));
        }
        if let Some(output) = output {
            usage.output_tokens = Some(usage.output_tokens.unwrap_or(0u64).saturating_add(output));
        }
        if let Some(cost) = cost {
            usage.cost_usd = Some(usage.cost_usd.unwrap_or(0.0) + cost);
        }
        usage.latency_ms = usage.latency_ms.saturating_add(latency);
    }
    usage
}

#[derive(Debug, Default)]
struct OrdinaryUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
    latency_ms: u64,
}

#[derive(Debug, Default)]
struct OrdinarySourceOutcome {
    reliability: Option<(String, String, bool)>,
    allowed_for_quality: bool,
    observed_model_provider: Option<String>,
    observed_model_name: Option<String>,
    observed_harness_name: Option<String>,
    judge_calibration_status: Option<String>,
    usage: OrdinaryUsage,
}

fn run_loaded_spec_with_harbor_tasks(
    db_path: &Path,
    spec: &EvalSpec,
    spec_path: &Path,
    out: Option<&Path>,
    options: &RunOptions,
    harbor_task_ids: &[String],
) -> anyhow::Result<ExecutionResult<RunReport>> {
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
    let ExecutionResult {
        report: eval,
        ordinary_outcome,
    } = run_runner_with_harbor_tasks(
        db_path,
        spec,
        runner,
        spec_path,
        &out,
        options,
        harbor_task_ids,
    )?;
    let report = RunReport {
        schema_version: RUN_REPORT_SCHEMA,
        output_dir: out.display().to_string(),
        evals: vec![eval],
    };
    write_json(&out.join("run-report.json"), &report)?;
    Ok(ExecutionResult {
        report,
        ordinary_outcome,
    })
}

pub(crate) fn load_spec(spec_path: &Path) -> anyhow::Result<EvalSpec> {
    let bytes = std::fs::read(spec_path)
        .with_context(|| format!("reading eval spec {}", spec_path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {} as a Crucible EvalSpec", spec_path.display()))
}

pub(crate) fn default_output_dir_for_spec(spec: &EvalSpec, spec_path: &Path) -> PathBuf {
    Path::new("runs/local").join(spec_id(spec, spec_path))
}

fn now_rfc3339() -> String {
    crate::run_store::rfc3339_millis(OffsetDateTime::now_utc())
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
    Ok(run_runner_with_harbor_tasks(
        &crate::run_store::default_db_path(),
        spec,
        runner,
        spec_path,
        out,
        options,
        &[],
    )?
    .report)
}

fn run_runner_with_harbor_tasks(
    db_path: &Path,
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    options: &RunOptions,
    harbor_task_ids: &[String],
) -> anyhow::Result<ExecutionResult<EvalReport>> {
    if !harbor_task_ids.is_empty() && runner.kind != RunnerKind::HarborTask {
        anyhow::bail!("--task is supported only with a harbor_task runner");
    }
    if options.prompt_model.is_some() && runner.kind != RunnerKind::PromptBenchmark {
        anyhow::bail!("model override can only be used with a prompt_benchmark runner");
    }
    match runner.kind {
        RunnerKind::KeyRecall => run_key_recall(spec, runner, spec_path, out),
        RunnerKind::PromptBenchmark => run_prompt_benchmark(spec, runner, spec_path, out, options),
        RunnerKind::AgenticJudge => run_agentic_judge(spec, runner, spec_path, out),
        RunnerKind::HarborTask => {
            run_harbor_task_with_selection(db_path, spec, runner, spec_path, out, harbor_task_ids)
                .map(|report| ExecutionResult {
                    report,
                    ordinary_outcome: None,
                })
        }
    }
}

fn run_key_recall(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
) -> anyhow::Result<ExecutionResult<EvalReport>> {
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
) -> anyhow::Result<ExecutionResult<EvalReport>> {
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
    Ok(ExecutionResult {
        report: eval,
        ordinary_outcome: Some(OrdinarySourceOutcome {
            reliability: reliability_failure.as_ref().map(|failure| {
                (
                    failure.class.clone(),
                    failure.code.clone(),
                    failure.retryable,
                )
            }),
            allowed_for_quality: true,
            ..OrdinarySourceOutcome::default()
        }),
    })
}

fn run_key_recall_cerberus_receipts(
    spec: &EvalSpec,
    runner: &RunnerSpec,
    spec_path: &Path,
    out: &Path,
    candidate_id: &str,
    tasks: &[CerberusReceiptTask],
) -> anyhow::Result<ExecutionResult<EvalReport>> {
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
    Ok(ExecutionResult {
        report: eval,
        ordinary_outcome: Some(OrdinarySourceOutcome {
            allowed_for_quality: true,
            ..OrdinarySourceOutcome::default()
        }),
    })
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
) -> anyhow::Result<ExecutionResult<EvalReport>> {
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
) -> anyhow::Result<ExecutionResult<EvalReport>> {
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
    Ok(ExecutionResult {
        report: eval,
        ordinary_outcome: Some(OrdinarySourceOutcome {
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
            ..OrdinarySourceOutcome::default()
        }),
    })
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
mod tests;
