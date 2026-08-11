//! SQLite run ledger for Crucible-owned benchmark executions.
//!
//! The ledger is deliberately boring: one invocation row, one row per eval
//! result, artifact pointers, and runner-specific task rows where Crucible knows
//! how to index them. Full JSON copies stay with each row so future
//! `RunRecord`/`EvaluationCard` materialization can migrate forward without
//! reparsing chat or relying on a loose artifact still existing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use crucible_core::{
    bootstrap_envelope, minimum_detectable_effect_paired, required_n_paired, CandidateKind,
    DeltaVerdict, EvalSpec, EvaluationCard, ExchangeStatus, FixtureRef, McnemarOutcome,
    PairedComparison, Provenance, ResourceEnvelope, RunRecord, RunScore, RunnerExchangeRequest,
    RunnerExchangeResult, EVALUATION_CARD_SCHEMA, RUN_RECORD_SCHEMA, TRACE_SCHEMA,
};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::eval_run::{EvalReport, RunReport};
use crate::runner_exchange::{
    canonical_agent_allowed_hosts_digest, canonical_agent_kwargs_digest, canonical_json_sha256,
    CanonicalTaskReceipt,
};
use ledger::{
    ArtifactPath, AttemptIdentity, AttemptRegistration, NormalizedDefinition, RequestedTreatment,
    ScoreFields, TerminalOutcome, UsageFields,
};
mod census;
mod compatibility;
pub(crate) mod ledger;
mod storage;
pub use compatibility::persist_report;
pub(crate) use compatibility::{
    begin_runner_exchange, finalize_and_project_harbor, finalize_and_project_runner_exchange,
    persist_report_with_registration, prevalidate_harbor_trial, HarborTrialProjection,
};
#[cfg(test)]
use compatibility::{
    harbor_receipt_config_id, merge_spec_metadata, pass_k_config_id,
    persist_runner_exchange_projection_tx, EvidenceMetadata,
};
pub(crate) use storage::open_initialized;
#[cfg(test)]
use storage::RUN_LEDGER_BUSY_TIMEOUT_MS;
#[cfg(test)]
mod runner_exchange_projection_tests;
#[cfg(test)]
use census::CENSUS_COMPARISON_SCHEMA;
#[cfg(test)]
use census::{
    census_bootstrap_seed, census_cell_from_input, census_harness_comparisons,
    census_pair_identity_match, census_task_identity, CensusCellInput,
};
pub use census::{compare_census, CensusComparison, PersistedHarborTrial};

/// Default local run ledger path. The whole `runs/` tree is gitignored because
/// real eval runs may contain proprietary diffs and raw model output.
pub const DEFAULT_DB_PATH: &str = "runs/local/crucible-runs.sqlite";

/// Resolve the run ledger path when no explicit `--db`/`db` argument was
/// given: `CRUCIBLE_DB` (the central-ledger override, factory-fleet ff-s1)
/// when set and non-empty, else [`DEFAULT_DB_PATH`]. The CLI's own `db`
/// clap args get the identical flag > env > default precedence for free via
/// clap's `env = "CRUCIBLE_DB"` attribute (which also resolves against the
/// same [`DEFAULT_DB_PATH`] default and surfaces the var in `--help`); MCP's
/// tool handlers have no clap layer to lean on, so they call this directly.
pub fn default_db_path() -> PathBuf {
    match std::env::var("CRUCIBLE_DB") {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(DEFAULT_DB_PATH),
    }
}

/// Default significance threshold for the paired McNemar verdict in
/// [`compare_configs`].
pub const DEFAULT_ALPHA: f64 = 0.05;

/// Target power for [`PowerResolution`]'s resolution ratio and MDE
/// (Kotawala's own `(alpha=.05, power=.8)` convention, arXiv:2605.30315).
/// Fixed, not user-configurable today — `--alpha` already threads through to
/// the McNemar verdict itself; adding a second CLI knob for power is not
/// justified until an operator actually needs a different target.
pub const RESOLUTION_TARGET_POWER: f64 = 0.8;

const RUN_STORE_SCHEMA: &str = "crucible.run_store.v1";

#[derive(Debug, Clone, Serialize)]
pub struct PersistedReport {
    pub schema_version: &'static str,
    pub db: String,
    pub invocation_id: String,
    pub output_dir: String,
    pub run_report: String,
    pub run_records: usize,
    pub prompt_task_results: usize,
    pub harbor_task_results: usize,
}

/// Filter for [`list_runs`]. `None` fields are unconstrained.
#[derive(Debug, Default, Clone, Copy)]
pub struct RunListFilter<'a> {
    pub benchmark: Option<&'a str>,
    pub config: Option<&'a str>,
    pub model: Option<&'a str>,
    /// Agent harness identity to filter on (backlog 027), e.g. `claude-code`.
    pub harness: Option<&'a str>,
    pub since_unix_ms: Option<i64>,
    pub until_unix_ms: Option<i64>,
    /// Cap on the number of rows returned. `None` is unconstrained (every
    /// matching row comes back, the historical no-pagination behavior) —
    /// callers that want a bounded page set this explicitly.
    pub limit: Option<i64>,
    /// Rows to skip before the first returned row, applied after `ORDER BY`.
    /// Ignored (treated as 0) when `limit` is `None`.
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct RunList {
    pub schema_version: &'static str,
    pub db: String,
    pub benchmark: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
    pub runs: Vec<StoredRun>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoredRun {
    pub run_id: String,
    pub invocation_id: String,
    pub benchmark_id: String,
    pub title: String,
    pub runner_kind: String,
    pub config_id: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub created_at_unix_ms: i64,
    pub output_dir: String,
    pub run_report: String,
    pub evidence_path: Option<String>,
    pub spec_path: Option<String>,
    /// Pointer to this run's persisted `crucible.trace.v1` artifact (backlog
    /// 030), when the runner populated one. `None` for a runner kind not yet
    /// wired to emit a trace, or a run predating this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_path: Option<String>,
    pub score_metric: String,
    pub successes: u64,
    pub n: u64,
    pub point: Option<f64>,
    pub lower: f64,
    pub upper: f64,
    pub confidence: f64,
    pub method: String,
    /// Agent harness identity recorded for this run (backlog 027), e.g.
    /// `claude-code`. `None` for runs whose evidence predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Tool ids available to the harness during this run (backlog 027).
    /// Empty for runs whose evidence predates the field or declared none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_allowlist: Vec<String>,
    /// Whether this run's score may back a trusted comparison or
    /// findings-journal signal (backlog 971). `true` for every runner kind
    /// the calibration gate does not apply to (`key_recall`,
    /// `prompt_benchmark`, `harbor_task`). For `agentic_judge`, `true` only
    /// when the run's `CalibrationRecord.unlocked` was `true`; a run with no
    /// calibration tasks at all is untrusted (diagnostic, not licensed) —
    /// the same "locked/unlicensed until measured" default
    /// [`crucible_core::judge_licence_key`] uses. `true` by default for runs
    /// persisted before this field existed (`DEFAULT 1` on migration): an
    /// older ledger predates the gate and is not retroactively distrusted.
    pub trusted: bool,
    /// This run's uniform `response_model` across its own tasks (backlog
    /// 973's API-drift tripwire: a provider can silently update a model
    /// behind a slug — `requested_model != response_model` is the signal,
    /// `None` when this run's own tasks disagreed on `response_model`, or when
    /// no response model was recorded. The absence is distinct from a model
    /// identity and must not be replaced with a requested-model sentinel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// This run's grader/scoring identity (backlog 974): the same aggregate
    /// already folded into `config_id`, carried as its own field so
    /// `compare_configs` can test axis equality directly. Empty for runner
    /// kinds this does not apply to (`harbor_task`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scoring_id: String,
    /// This run's declared resource envelope (backlog 974), when it is an
    /// env-backed (`harbor_task`) run whose corpus author configured one.
    /// `None` for every other runner kind, and for a `harbor_task` run with
    /// no envelope declared at all — the absence itself is meaningful to
    /// `compare_configs` (an uncontrolled comparison), not just "no data."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_envelope: Option<ResourceEnvelope>,
    /// Full `git rev-parse HEAD` sha of the repo containing this run's spec
    /// file, captured at persist time from the spec's containing directory
    /// (factory-fleet ff-s1). `None` for a built-in receipt run, a spec
    /// outside any git checkout, or when `git` itself failed — provenance is
    /// metadata, never a run precondition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// Basename of `git rev-parse --show-toplevel` for the same repo. `None`
    /// under the same conditions as [`StoredRun::git_sha`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Reliability-only receipt classification. These fields are absent for
    /// quality runs and never participate in score aggregation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_task_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_manifest_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_set_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_set_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kwargs_base_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoredExchangeReference {
    pub record_id: i64,
    pub exchange_id: String,
    pub request_ref: String,
    pub result_ref: String,
}

#[derive(Debug, Serialize)]
pub struct RunDetail {
    pub schema_version: &'static str,
    pub db: String,
    pub run: StoredRun,
    pub artifacts: Vec<StoredArtifact>,
    pub prompt_tasks: Vec<StoredPromptTask>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harbor_tasks: Vec<StoredHarborTask>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub census_receipts: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exchange_references: Vec<StoredExchangeReference>,
    pub run_record: Option<Value>,
    pub evaluation_card: Option<Value>,
    pub eval_json: Value,
}

#[derive(Debug, Serialize)]
pub struct StoredArtifact {
    pub path: String,
    pub kind: String,
}

/// A per-task quality outcome that Crucible's paired comparison discipline
/// ([`paired_mcnemar`]) can join on. `None` preserves an ineligible prompt
/// task or reliability trial without adding it to the quality denominator.
pub(crate) trait TaskOutcome {
    fn task_id(&self) -> &str;
    fn comparison_task_digest(&self) -> Option<&str> {
        None
    }
    fn passed(&self) -> Option<bool>;
}

impl<T: TaskOutcome + ?Sized> TaskOutcome for &T {
    fn task_id(&self) -> &str {
        (**self).task_id()
    }
    fn comparison_task_digest(&self) -> Option<&str> {
        (**self).comparison_task_digest()
    }
    fn passed(&self) -> Option<bool> {
        (**self).passed()
    }
}

#[derive(Debug, Serialize)]
pub struct StoredPromptTask {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_metric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_k: Option<u64>,
    pub passed: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub quality_eligible: bool,
    pub latency_ms: Option<u64>,
    pub response_id: Option<String>,
    pub requested_model: Option<String>,
    pub response_model: Option<String>,
    pub prompt_hash: Option<String>,
    pub rubric_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked_results: Vec<StoredTrackedCheck>,
    #[serde(rename = "prompt_tokens")]
    pub input_units: Option<u64>,
    #[serde(rename = "completion_tokens")]
    pub output_units: Option<u64>,
    #[serde(rename = "total_tokens")]
    pub total_units: Option<u64>,
    pub cost_usd: Option<f64>,
    pub output_text: Option<String>,
    pub evidence_json: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTrackedCheck {
    pub id: String,
    pub passed: bool,
}

impl TaskOutcome for StoredPromptTask {
    fn task_id(&self) -> &str {
        &self.task_id
    }
    fn passed(&self) -> Option<bool> {
        self.quality_eligible.then_some(self.passed)
    }
}

/// One Harbor task's stored outcome (backlog/Powder crucible-034). Reliability
/// trials keep their evidence with `passed` and `reward` unset, so they cannot
/// enter quality scores or paired comparisons.
#[derive(Debug, Serialize)]
pub struct StoredHarborTask {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_task_digest: Option<String>,
    pub quality_eligible: bool,
    pub passed: Option<bool>,
    pub reward: Option<f64>,
    pub reward_breakdown_json: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reliability_failure: Option<Value>,
    pub agent_name: String,
    pub harbor_task_ref: String,
    pub latency_ms: Option<u64>,
    pub verifier_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    pub evidence_json: Value,
}

impl TaskOutcome for StoredHarborTask {
    fn comparison_task_digest(&self) -> Option<&str> {
        self.comparison_task_digest.as_deref()
    }
    fn task_id(&self) -> &str {
        &self.task_id
    }
    fn passed(&self) -> Option<bool> {
        self.passed
    }
}

#[derive(Debug, Serialize)]
pub struct ConfigComparison {
    pub schema_version: &'static str,
    pub db: String,
    pub benchmark: String,
    pub left_query: String,
    pub right_query: String,
    pub left: StoredRun,
    pub right: StoredRun,
    pub delta_point: Option<f64>,
    /// Prompt task ids present in both the left and right run's task rows.
    /// `0` when either run has no indexed prompt tasks or the two runs share
    /// no task id — the comparison then falls back to the unpaired
    /// descriptive delta.
    pub common_tasks: usize,
    /// The paired McNemar outcome over `common_tasks`, present only when
    /// `common_tasks > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<McnemarOutcome>,
    /// Kotawala's resolution diagnostic (arXiv:2605.30315) for `paired`,
    /// present under the same condition. `None` alongside `paired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<PowerResolution>,
    pub class_breakdowns: Vec<ClassComparison>,
    pub comparison_kind: &'static str,
    pub note: &'static str,
    /// Backlog 973: set when `left`/`right` were both requested under the
    /// **same** model slug but recorded different non-empty
    /// `response_model` values — a provider may have silently changed the
    /// model behind that slug between the two runs. `None` when the two
    /// sides name different requested models (an intentional comparison,
    /// not drift) or when their response models agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model_drift_warning: Option<String>,
    /// Backlog 974: which identity axis (or axes) the observed delta is
    /// attributable to, derived from the actual diff between `left`/`right`
    /// — never assumed from the query strings. `"model_delta"` when only
    /// `model` differs, `"harness_delta"` when only `harness` differs, and
    /// `"prompt_delta"` when only the persisted system-prompt hash differs.
    /// `"config_delta"` otherwise (zero, or two-or-more, axes differ —
    /// unattributable to any single one; see `attribution_note`).
    pub attribution: &'static str,
    /// Present alongside `attribution: "config_delta"`, explaining exactly
    /// which axes differed. `None` for `model_delta`/`harness_delta`/`prompt_delta`,
    /// where the label alone already says which single axis moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_note: Option<String>,
    /// Backlog 974: set for an env-backed (`harbor_task`) comparison whose
    /// declared resource envelopes mismatch, or that declared none at all
    /// while its delta is small enough that Anthropic's Feb 2026
    /// infrastructure-noise finding (a 6pp swing from CPU/RAM headroom-vs-
    /// limit configuration alone) could plausibly explain it. `None` for
    /// non-env-backed comparisons, or when both sides declared matching
    /// envelopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_envelope_caveat: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClassComparison {
    pub class: String,
    pub left_successes: u64,
    pub left_n: u64,
    pub left_point: Option<f64>,
    pub right_successes: u64,
    pub right_n: u64,
    pub right_point: Option<f64>,
    pub delta_point: Option<f64>,
    pub common_tasks: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<McnemarOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<PowerResolution>,
}

/// Kotawala's resolution diagnostic (*Resolution Diagnostics for Paired LLM
/// Evaluation*, arXiv:2605.30315) for one paired McNemar comparison: does
/// `common_tasks` actually carry enough paired trials to resolve the effect
/// this comparison observed, and — separately — what effect size its actual
/// sample size *could* have resolved. His audit found 11/40 Open LLM
/// Leaderboard v1 pairwise rankings and 4-6/9 MMLU-Pro adjacent-rank pairs
/// unresolved at `(alpha=.05, power=.8)` despite being reported as ranked
/// differences.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct PowerResolution {
    /// `q = common_tasks / required_n`: this comparison's actual paired
    /// sample size over the minimum needed to resolve its own observed
    /// discordant imbalance at `(alpha, power)`. `q >= 1.0` means the
    /// comparison was adequately powered for the effect it actually showed.
    /// `None` when the observed imbalance is exactly zero (`b == c`) — no
    /// finite required-N exists to divide by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_ratio: Option<f64>,
    /// N* — the denominator behind `resolution_ratio`. `None` alongside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_n: Option<u64>,
    /// The smallest `|delta|` this comparison's actual `common_tasks` count,
    /// at its observed paired variance, could resolve at `(alpha, power)`.
    /// `None` only when there were no discordant pairs at all to estimate a
    /// variance from (`b + c == 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_detectable_effect: Option<f64>,
    pub alpha: f64,
    pub power: f64,
    /// For an `InsideNoiseFloor` verdict, distinguishes "no_effect"
    /// (adequately powered to see an effect this size and found none) from
    /// "underpowered" (the sample size could not have resolved an effect
    /// this size, so `InsideNoiseFloor` here means "unknown", not "equal").
    /// Always `"signal"` for a `Signal` verdict — the distinction only
    /// matters when the null was not rejected. `"no_discordance"` is the
    /// edge case where the two configs agreed on literally every shared
    /// task (`b + c == 0`): there is no discordance to be underpowered
    /// *about*, distinct from a measured-but-balanced imbalance.
    pub diagnosis: &'static str,
}

/// Build the [`PowerResolution`] for one [`McnemarOutcome`] over `n` shared
/// paired trials, at `alpha` (mirrors the comparison's own `--alpha`) and
/// the fixed [`RESOLUTION_TARGET_POWER`].
fn resolve_power(paired: &McnemarOutcome, n: usize, alpha: f64) -> PowerResolution {
    let n = n as u64;
    let power = RESOLUTION_TARGET_POWER;
    let required_n = required_n_paired(paired.b, paired.c, n, alpha, power);
    let resolution_ratio = required_n.map(|required| n as f64 / required as f64);
    let minimum_detectable_effect =
        minimum_detectable_effect_paired(paired.b, paired.c, n, alpha, power);
    let diagnosis = match paired.verdict {
        DeltaVerdict::Signal => "signal",
        DeltaVerdict::InsideNoiseFloor if paired.b == paired.c => {
            if paired.b.saturating_add(paired.c) == 0 {
                // No discordant pairs at all: the two configs agreed on
                // literally every shared task. There is no discordance to
                // be "underpowered" about.
                "no_discordance"
            } else {
                // A measured, perfectly balanced tie (e.g. b = c = 5): this
                // IS McNemar's own strongest "no evidence of a difference"
                // case, not an artifact of too little data.
                "no_effect"
            }
        }
        DeltaVerdict::InsideNoiseFloor => match resolution_ratio {
            Some(q) if q >= 1.0 => "no_effect",
            // Covers both "adequately measured but the ratio is < 1" and the
            // degenerate case where `required_n_paired` itself returns
            // `None` (e.g. every shared task is discordant and unanimous in
            // one direction — the per-pair variance estimate collapses to
            // zero from too few pairs to show any spread, not from a real
            // absence of effect).
            _ => "underpowered",
        },
    };
    PowerResolution {
        resolution_ratio,
        required_n,
        minimum_detectable_effect,
        alpha,
        power,
        diagnosis,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReliabilityFailure {
    pub task_id: String,
    pub run_id: String,
    pub trial: Option<u64>,
    pub class: String,
    pub stage: String,
    pub code: String,
    pub retryable: bool,
    pub detail: String,
}

/// Typed inputs from an ordinary runner's completed execution. Report metadata
/// may still populate compatibility projections, but it never classifies the
/// canonical terminal row once this input exists.
pub(crate) struct OrdinaryTerminalInput<'a> {
    pub eval: &'a EvalReport,
    pub reliability: Option<(String, String, bool)>,
    pub allowed_for_quality: bool,
    pub observed_model_provider: Option<String>,
    pub observed_model_name: Option<String>,
    pub observed_reasoning_effort: Option<String>,
    pub observed_harness_name: Option<String>,
    pub observed_harness_version: Option<String>,
    pub observed_composition: Option<String>,
    pub judge_calibration_status: Option<String>,
    pub usage: UsageFields,
    pub decision: Option<String>,
}

/// A judge's standing calibration licence, as of its most recent measurement
/// under this exact (model, prompt, rubric-set) identity — see
/// [`crucible_core::judge_licence_key`]. `None` from [`judge_licence_status`]
/// means no run has ever measured this exact identity: locked/unlicensed,
/// the same as a judge that failed calibration, since there is no positive
/// evidence to license it.
#[derive(Debug, Serialize)]
pub struct JudgeLicenceStatus {
    pub schema_version: &'static str,
    pub licence_key: String,
    pub judge_model: String,
    pub unlocked: bool,
    pub n: u64,
    pub agreement: f64,
    pub cohen_kappa: f64,
    pub false_positive_rate: f64,
    pub false_negative_rate: f64,
    pub unlock_threshold: f64,
    pub self_evaluation_bias_risk: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generator_id: Option<String>,
    pub run_id: String,
    pub updated_at_unix_ms: i64,
    /// The full `CalibrationRecord` JSON from the run that set this licence,
    /// for a consumer that wants more than the flattened columns above.
    pub calibration_json: Value,
}

/// Look up a judge's standing calibration licence by its
/// [`crucible_core::judge_licence_key`]. `Ok(None)` means no run has ever
/// measured this exact (model, prompt, rubric-set) identity — read as
/// locked/unlicensed, the safe default a caller should treat identically to
/// an explicit `unlocked: false`.
pub fn judge_licence_status(
    db_path: &Path,
    licence_key: &str,
) -> Result<Option<JudgeLicenceStatus>> {
    let conn = open_initialized(db_path)?;
    conn.query_row(
        "SELECT licence_key, judge_model, unlocked, n, agreement, cohen_kappa,
                false_positive_rate, false_negative_rate, unlock_threshold,
                self_evaluation_bias_risk, generator_id, run_id,
                updated_at_unix_ms, calibration_json
         FROM judge_licences
         WHERE licence_key = ?1",
        params![licence_key],
        |row| {
            let calibration_json: String = row.get(13)?;
            Ok(JudgeLicenceStatus {
                schema_version: RUN_STORE_SCHEMA,
                licence_key: row.get(0)?,
                judge_model: row.get(1)?,
                unlocked: row.get(2)?,
                n: i64_to_u64(row.get(3)?),
                agreement: row.get(4)?,
                cohen_kappa: row.get(5)?,
                false_positive_rate: row.get(6)?,
                false_negative_rate: row.get(7)?,
                unlock_threshold: row.get(8)?,
                self_evaluation_bias_risk: row.get(9)?,
                generator_id: row.get(10)?,
                run_id: row.get(11)?,
                updated_at_unix_ms: row.get(12)?,
                calibration_json: serde_json::from_str(&calibration_json).unwrap_or(Value::Null),
            })
        },
    )
    .optional()
    .context("querying judge licence status")
}

fn validate_db_write_path(db_path: &Path) -> Result<()> {
    let cwd = lexical_normalize(&std::env::current_dir().context("reading current directory")?);
    let absolute = if db_path.is_absolute() {
        lexical_normalize(db_path)
    } else {
        lexical_normalize(&cwd.join(db_path))
    };
    let ignored_runs = lexical_normalize(&cwd.join("runs"));

    if absolute.starts_with(&cwd) && !absolute.starts_with(&ignored_runs) {
        anyhow::bail!(
            "run database path inside this checkout must live under gitignored runs/; got {}",
            db_path.display()
        );
    }
    Ok(())
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Best-effort git provenance for one persisted run (factory-fleet ff-s1),
/// captured from `spec_path`'s **containing directory** — not the process's
/// own CWD, so a run launched from anywhere (an MCP client's cwd, `serve`'s
/// cwd) still records the repo the spec itself lives in. `(None, None)` when
/// there is no spec path (a built-in receipt run), the directory isn't inside
/// a git checkout, or `git` isn't available/fails — provenance is metadata
/// attached to a run that already persisted successfully, never a
/// precondition for persisting it.
pub(crate) fn git_provenance(spec_path: Option<&str>) -> (Option<String>, Option<String>) {
    let dir = match spec_path.and_then(|path| Path::new(path).parent()) {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => return (None, None),
    };
    let git_sha = run_git(&dir, &["rev-parse", "HEAD"]);
    let repo = run_git(&dir, &["remote", "get-url", "origin"])
        .and_then(|remote| repository_name(&remote))
        .or_else(|| {
            run_git(&dir, &["rev-parse", "--show-toplevel"]).and_then(|toplevel| {
                Path::new(&toplevel)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
        });
    (git_sha, repo)
}

fn repository_name(remote: &str) -> Option<String> {
    let segment = remote
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()?;
    let name = segment.strip_suffix(".git").unwrap_or(segment);
    (!name.is_empty()).then(|| name.to_string())
}

/// Run `git <args>` in `dir`, returning trimmed stdout on a successful exit
/// and `None` for every other outcome (not a git repo, `git` missing, a
/// non-zero exit, or non-UTF8 output) — a failure here is never a reason to
/// fail or warn-spam the run it was captured for.
fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}
fn receipt_only_runs(conn: &Connection, filter: RunListFilter<'_>) -> Result<Vec<StoredRun>> {
    let mut statement = conn
        .prepare(
            "SELECT c.crucible_run_id, e.invocation_id, c.campaign_id, c.trial_id,
                c.created_at_unix_ms, e.harness, e.model_provider, e.model_name,
                e.git_sha, e.repo, c.receipt_json
             FROM harness_census_receipts c
             JOIN runner_exchange_records e ON e.record_id = c.exchange_record_id
             ORDER BY c.created_at_unix_ms DESC, c.crucible_run_id DESC",
        )
        .context("preparing receipt-only run query")?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
            ))
        })
        .context("querying receipt-only runs")?;
    let mut runs = Vec::new();
    for row in rows {
        let (
            run_id,
            invocation_id,
            benchmark_id,
            trial_id,
            created_at_unix_ms,
            harness,
            provider,
            model,
            git_sha,
            repo,
            receipt_json,
        ) = row.context("reading receipt-only run")?;
        let receipt: Value = serde_json::from_str(&receipt_json)
            .with_context(|| format!("parsing census receipt for run {run_id:?}"))?;
        if receipt.get("trial_status").and_then(Value::as_str) != Some("reliability_failure") {
            continue;
        }
        let run = receipt_only_stored_run(
            &run_id,
            ReceiptOnlyIdentity {
                invocation_id,
                campaign_id: benchmark_id,
                trial_id,
                created_at_unix_ms,
                harness,
                provider,
                model,
                git_sha,
                repo,
            },
            &receipt,
        );
        if filter
            .benchmark
            .is_some_and(|value| value != run.benchmark_id)
            || filter.config.is_some_and(|value| value != run.config_id)
            || filter
                .model
                .is_some_and(|value| value != run.model.as_deref().unwrap_or_default())
            || filter
                .harness
                .is_some_and(|value| value != run.harness.as_deref().unwrap_or_default())
            || filter
                .since_unix_ms
                .is_some_and(|value| run.created_at_unix_ms < value)
            || filter
                .until_unix_ms
                .is_some_and(|value| run.created_at_unix_ms > value)
        {
            continue;
        }
        runs.push(run);
    }
    Ok(runs)
}

pub fn list_runs(db_path: &Path, filter: RunListFilter<'_>) -> Result<RunList> {
    let conn = open_initialized(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT run_id, invocation_id, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric,
                successes, n, point, lower, upper, confidence, score_method,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
                stage_manifest_digest, task_set_digest, comparison_task_digest, task_set_size,
                retry_policy_digest, agent_kwargs_base_digest, cell_status
             FROM run_records
             WHERE (?1 IS NULL OR benchmark_id = ?1)
               AND (?2 IS NULL OR config_id = ?2)
               AND (?3 IS NULL OR model = ?3)
               AND (?4 IS NULL OR created_at_unix_ms >= ?4)
               AND (?5 IS NULL OR created_at_unix_ms <= ?5)
               AND (?6 IS NULL OR harness = ?6)
             ORDER BY created_at_unix_ms DESC, run_id DESC",
        )
        .context("preparing run list query")?;
    let mut runs = stmt
        .query_map(
            params![
                filter.benchmark,
                filter.config,
                filter.model,
                filter.since_unix_ms,
                filter.until_unix_ms,
                filter.harness,
            ],
            row_to_stored_run,
        )
        .context("querying run list")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading run list rows")?;
    runs.extend(receipt_only_runs(&conn, filter)?);
    runs.sort_by(|left, right| {
        right
            .created_at_unix_ms
            .cmp(&left.created_at_unix_ms)
            .then_with(|| right.run_id.cmp(&left.run_id))
    });
    let offset = if filter.limit.is_some() {
        usize::try_from(filter.offset.unwrap_or(0).max(0)).unwrap_or(usize::MAX)
    } else {
        0
    };
    if offset >= runs.len() {
        runs.clear();
    } else if offset > 0 {
        runs.drain(..offset);
    }
    if let Some(limit) = filter.limit.filter(|value| *value >= 0) {
        runs.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }

    Ok(RunList {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        benchmark: filter.benchmark.map(str::to_string),
        config: filter.config.map(str::to_string),
        model: filter.model.map(str::to_string),
        harness: filter.harness.map(str::to_string),
        since_unix_ms: filter.since_unix_ms,
        until_unix_ms: filter.until_unix_ms,
        limit: filter.limit,
        offset: filter.offset,
        runs,
    })
}

pub fn show_run(db_path: &Path, run_id: &str) -> Result<RunDetail> {
    let conn = open_initialized(db_path)?;
    let run = conn
        .query_row(
            "SELECT run_id, invocation_id, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric,
                successes, n, point, lower, upper, confidence, score_method,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
                stage_manifest_digest, task_set_digest, comparison_task_digest, task_set_size,
                retry_policy_digest, agent_kwargs_base_digest, cell_status
             FROM run_records
             WHERE run_id = ?1",
            params![run_id],
            row_to_stored_run,
        )
        .optional()
        .context("querying run detail")?;
    let Some(run) = run else {
        return show_receipt_only(&conn, db_path, run_id)?
            .with_context(|| format!("run id {run_id:?} not found"));
    };

    let eval_json: String = conn
        .query_row(
            "SELECT eval_json FROM run_records WHERE run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .context("loading stored eval JSON")?;
    let eval_json = serde_json::from_str(&eval_json).context("parsing stored eval JSON")?;

    let artifacts = query_artifacts(&conn, run_id)?;
    let prompt_tasks = query_prompt_tasks(&conn, run_id)?;
    let harbor_tasks = query_harbor_tasks(&conn, run_id)?;
    let census_receipts = query_census_receipts(&conn, run_id)?;
    let exchange_references = query_exchange_references(&conn, run_id)?;
    let materialization = query_materialization(&conn, run_id)?;
    Ok(RunDetail {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        run,
        artifacts,
        prompt_tasks,
        harbor_tasks,
        census_receipts,
        exchange_references,
        run_record: materialization
            .as_ref()
            .map(|materialization| materialization.run_record.clone()),
        evaluation_card: materialization.map(|materialization| materialization.evaluation_card),
        eval_json,
    })
}
struct ReceiptOnlyIdentity {
    invocation_id: String,
    campaign_id: String,
    trial_id: String,
    created_at_unix_ms: i64,
    harness: String,
    provider: Option<String>,
    model: Option<String>,
    git_sha: String,
    repo: String,
}

fn receipt_only_stored_run(
    run_id: &str,
    ReceiptOnlyIdentity {
        invocation_id,
        campaign_id,
        trial_id,
        created_at_unix_ms,
        harness,
        provider,
        model,
        git_sha,
        repo,
    }: ReceiptOnlyIdentity,
    receipt: &Value,
) -> StoredRun {
    StoredRun {
        run_id: run_id.to_string(),
        invocation_id,
        benchmark_id: campaign_id,
        title: trial_id.clone(),
        runner_kind: "harbor_task".to_string(),
        config_id: format!("reliability:{trial_id}"),
        provider,
        model,
        created_at_unix_ms,
        output_dir: "sqlite:harness_census_receipts".to_string(),
        run_report: format!("sqlite:harness_census_receipts/{run_id}"),
        evidence_path: None,
        spec_path: None,
        score_metric: "reliability_failure".to_string(),
        successes: 0,
        n: 0,
        point: None,
        lower: 0.0,
        upper: 0.0,
        confidence: 0.0,
        method: "none".to_string(),
        harness: Some(harness),
        tool_allowlist: Vec::new(),
        trace_path: None,
        trusted: false,
        response_model: receipt
            .get("response_model_attestation")
            .and_then(Value::as_str)
            .map(str::to_string),
        scoring_id: String::new(),
        resource_envelope: None,
        git_sha: (!git_sha.is_empty()).then_some(git_sha),
        failure_class: receipt
            .get("failure_class")
            .and_then(Value::as_str)
            .map(str::to_string),
        failure_stage: receipt
            .get("failure_stage")
            .and_then(Value::as_str)
            .map(str::to_string),
        failure_code: receipt
            .get("failure_code")
            .and_then(Value::as_str)
            .map(str::to_string),
        repo: (!repo.is_empty()).then_some(repo),
        cell_id: receipt
            .get("cell_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        cell_run_id: receipt
            .get("cell_run_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        stage_manifest_digest: receipt
            .get("stage_manifest_digest")
            .and_then(Value::as_str)
            .map(str::to_string),
        task_set_digest: receipt
            .get("task_set_digest")
            .and_then(Value::as_str)
            .map(str::to_string),
        comparison_task_digest: receipt
            .get("comparison_task_digest")
            .and_then(Value::as_str)
            .map(str::to_string),
        task_set_size: receipt.get("task_set_size").and_then(Value::as_u64),
        retry_policy_digest: receipt
            .get("retry_policy_digest")
            .and_then(Value::as_str)
            .map(str::to_string),
        agent_kwargs_base_digest: receipt
            .get("agent_kwargs_base_digest")
            .and_then(Value::as_str)
            .map(str::to_string),
        cell_status: Some("invalid".to_string()),
    }
}

fn show_receipt_only(conn: &Connection, db_path: &Path, run_id: &str) -> Result<Option<RunDetail>> {
    let identity: Option<ReceiptOnlyIdentity> = conn
        .query_row(
            "SELECT e.invocation_id, c.campaign_id, c.trial_id,
                c.created_at_unix_ms, e.harness, e.model_provider, e.model_name,
                e.git_sha, e.repo
             FROM harness_census_receipts c
             JOIN runner_exchange_records e ON e.record_id = c.exchange_record_id
             WHERE c.crucible_run_id = ?1 OR c.cell_run_id = ?1
             ORDER BY c.created_at_unix_ms, c.task_id, c.crucible_run_id
             LIMIT 1",
            params![run_id],
            |row| {
                Ok(ReceiptOnlyIdentity {
                    invocation_id: row.get(0)?,
                    campaign_id: row.get(1)?,
                    trial_id: row.get(2)?,
                    created_at_unix_ms: row.get(3)?,
                    harness: row.get(4)?,
                    provider: row.get(5)?,
                    model: row.get(6)?,
                    git_sha: row.get(7)?,
                    repo: row.get(8)?,
                })
            },
        )
        .optional()
        .context("querying receipt-only run identity")?;
    let Some(identity) = identity else {
        return Ok(None);
    };
    let census_receipts = query_census_receipts(conn, run_id)?;
    let Some(census_receipt) = census_receipts.first().cloned() else {
        return Ok(None);
    };
    let harbor_tasks = census_receipt
        .get("cell_run_id")
        .and_then(Value::as_str)
        .map(|cell_run_id| query_harbor_tasks(conn, cell_run_id))
        .transpose()?
        .unwrap_or_default();
    let exchange_references = query_exchange_references(conn, run_id)?;
    let run = receipt_only_stored_run(run_id, identity, &census_receipt);
    Ok(Some(RunDetail {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        run,
        artifacts: Vec::new(),
        prompt_tasks: Vec::new(),
        harbor_tasks,
        census_receipts,
        exchange_references,
        run_record: None,
        evaluation_card: None,
        eval_json: census_receipt,
    }))
}

/// One benchmark's score history for one config/model, oldest first.
#[derive(Debug, Serialize)]
pub struct ScoreHistory {
    pub schema_version: &'static str,
    pub db: String,
    pub benchmark: String,
    /// The config id or model slug queried — same either-match semantics as
    /// [`compare_configs`]'s `left`/`right`.
    pub config_query: String,
    /// Backlog 973's API-drift tripwire: set when two or more of `points`
    /// recorded a distinct non-empty `response_model` for this same
    /// requested slug — a provider may have silently changed the model
    /// behind it, so this history's trend line may not be comparing like
    /// with like. `None` when every point that recorded a response model
    /// agrees (or none did).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model_drift_warning: Option<String>,
    /// Score points ordered oldest to newest (`created_at_unix_ms` ascending),
    /// the longitudinal trend line for this benchmark/config pair.
    pub points: Vec<ScoreHistoryPoint>,
}

/// One point in a [`ScoreHistory`]: a stored run's score plus its timestamp.
#[derive(Debug, Clone, Serialize)]
pub struct ScoreHistoryPoint {
    pub run_id: String,
    pub created_at_unix_ms: i64,
    pub successes: u64,
    pub n: u64,
    pub point: Option<f64>,
    pub lower: f64,
    pub upper: f64,
    pub confidence: f64,
    pub method: String,
    /// This point's own [`StoredRun::response_model`], or `None` when no
    /// response model was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
}

/// Every stored run's score for one benchmark/config or model slug, ordered
/// oldest to newest — the time-series a longitudinal trend line reads
/// (backlog 027). `config` matches either the stored `config_id` or the
/// stored `model`, the same either-match rule [`compare_configs`]'s
/// `left`/`right` already use, so a caller can pass a bare model slug when
/// no richer config id was ever recorded.
pub fn score_history(db_path: &Path, benchmark: &str, config: &str) -> Result<ScoreHistory> {
    let conn = open_initialized(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT run_id, created_at_unix_ms, successes, n, point, lower, upper,
                confidence, score_method, response_model
             FROM run_records
             WHERE benchmark_id = ?1 AND (config_id = ?2 OR model = ?2)
             ORDER BY created_at_unix_ms ASC, run_id ASC",
        )
        .context("preparing score history query")?;
    let points = stmt
        .query_map(params![benchmark, config], |row| {
            Ok(ScoreHistoryPoint {
                run_id: row.get(0)?,
                created_at_unix_ms: row.get(1)?,
                successes: i64_to_u64(row.get(2)?),
                n: i64_to_u64(row.get(3)?),
                point: row.get(4)?,
                lower: row.get(5)?,
                upper: row.get(6)?,
                confidence: row.get(7)?,
                method: row.get(8)?,
                response_model: row.get(9)?,
            })
        })
        .context("querying score history")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading score history rows")?;

    let response_model_drift_warning = response_model_drift_warning(
        points
            .iter()
            .filter_map(|point| point.response_model.as_deref()),
        config,
    );

    Ok(ScoreHistory {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        benchmark: benchmark.to_string(),
        config_query: config.to_string(),
        response_model_drift_warning,
        points,
    })
}

/// Backlog 973: warn when the response models recorded across a set of runs
/// for **the same requested slug** disagree — the API-drift tripwire (a
/// provider silently updates the model behind a slug, making historical
/// results unreproducible). Empty entries (a run whose own tasks already
/// disagreed, or that recorded none) are excluded from the comparison itself
/// — they carry no informative model identity to disagree *with* — but do
/// not suppress a real drift signal among the entries that do.
fn response_model_drift_warning<'a>(
    response_models: impl Iterator<Item = &'a str>,
    query: &str,
) -> Option<String> {
    let mut distinct: Vec<&str> = response_models.filter(|model| !model.is_empty()).collect();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() > 1 {
        Some(format!(
            "Response model drift detected for {query:?}: observed {distinct:?} across these runs \
             — the provider may have silently changed the model behind this slug; historical \
             results may not be directly comparable."
        ))
    } else {
        None
    }
}

/// Compare the latest stored run per config/model under one benchmark.
///
/// When both runs carry indexed prompt task rows that share at least one task
/// id, the comparison is a paired [`McnemarOutcome`] over those shared tasks
/// (backlog 003's noise-floor discipline: the discordant pairs are the only
/// ones carrying information). Otherwise it falls back to the unpaired
/// descriptive delta between each run's own point estimate — the same
/// behavior as before this comparison learned to pair.
///
/// `strict` (backlog 974): when `true`, a comparison whose two runs differ on
/// more than one identity axis is refused outright (`paired`/`resolution`
/// left `None`) rather than rendered with an "unattributable" caveat — for a
/// caller that would rather see nothing than a delta it cannot credit to
/// anything.
pub fn compare_configs(
    db_path: &Path,
    benchmark: &str,
    left: &str,
    right: &str,
    alpha: f64,
    strict: bool,
) -> Result<ConfigComparison> {
    let conn = open_initialized(db_path)?;
    let left_run = latest_for_config(&conn, benchmark, left).with_context(|| {
        format!("no run found for benchmark {benchmark:?} and config/model {left:?}")
    })?;
    let right_run = latest_for_config(&conn, benchmark, right).with_context(|| {
        format!("no run found for benchmark {benchmark:?} and config/model {right:?}")
    })?;

    // Backlog 974: which identity axes actually differ between the two
    // resolved runs — not assumed from the query strings. SWE-bench-Lite
    // swung 2.7%->28.3% for the SAME model on harness alone; a delta between
    // runs differing on two axes at once is unattributable by construction.
    let (attribution, attribution_note) = attribution_for(&left_run, &right_run);
    let left_census_receipt = query_census_receipt(&conn, &left_run.run_id)?;
    let right_census_receipt = query_census_receipt(&conn, &right_run.run_id)?;
    if left_census_receipt.is_some() || right_census_receipt.is_some() {
        let same_field = |key: &str| {
            left_census_receipt
                .as_ref()
                .and_then(|value| value.get(key))
                == right_census_receipt
                    .as_ref()
                    .and_then(|value| value.get(key))
        };
        let complete = left_census_receipt.is_some()
            && right_census_receipt.is_some()
            && left_run.runner_kind == "harbor_task"
            && right_run.runner_kind == "harbor_task"
            && left_run.trusted
            && right_run.trusted
            && left_run.cell_status.as_deref() == Some("complete")
            && right_run.cell_status.as_deref() == Some("complete")
            && left_census_receipt
                .as_ref()
                .and_then(|value| value.get("task_set_size"))
                .and_then(Value::as_u64)
                .is_some_and(|size| size > 0)
            && right_census_receipt
                .as_ref()
                .and_then(|value| value.get("task_set_size"))
                .and_then(Value::as_u64)
                .is_some_and(|size| size > 0);
        let same_identity = [
            "campaign_id",
            "stage_manifest_digest",
            "task_set_digest",
            "task_set_size",
            "retry_policy_digest",
            "agent_kwargs_base_digest",
            "cohort_id",
            "model_requested",
            "effort_requested",
            "provider_route_resolved",
            "provider_effort_resolved",
            "harness",
            "harness_version",
            "adapter_digest",
            "tool_manifest_digest",
            "agent_allowed_hosts_digest",
            "network_mode",
            "transport_network_mode",
            "network_enforcement",
            "task_network_enforcement",
        ]
        .into_iter()
        .all(same_field);
        let composition_changed = !same_field("composition");
        let same_treatment_derivatives = [
            "row_id",
            "composition_digest",
            "context_digest",
            "skill_digest",
            "mcp_digest",
            "profile_digest",
        ]
        .into_iter()
        .all(same_field);
        let same_task_identity = {
            let receipt_identity = |run_id: &str| -> Result<Vec<(String, String)>> {
                let mut identities = query_census_receipts(&conn, run_id)?
                    .into_iter()
                    .map(|receipt| {
                        (
                            receipt
                                .get("task_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            receipt
                                .get("comparison_task_digest")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        )
                    })
                    .collect::<Vec<_>>();
                identities.sort();
                Ok(identities)
            };
            receipt_identity(&left_run.run_id)? == receipt_identity(&right_run.run_id)?
        };
        if !complete
            || !same_identity
            || !same_task_identity
            || (!composition_changed && !same_treatment_derivatives)
        {
            return Ok(ConfigComparison {
                schema_version: RUN_STORE_SCHEMA,
                db: db_path.display().to_string(),
                benchmark: benchmark.to_string(),
                left_query: left.to_string(),
                right_query: right.to_string(),
                left: left_run,
                right: right_run,
                delta_point: None,
                common_tasks: 0,
                paired: None,
                resolution: None,
                class_breakdowns: Vec::new(),
                comparison_kind: "census_cell_refused",
                note: "Refused: Harbor census comparisons require two complete trusted cells with matching nonzero task-set identity, cohort, stage, runtime, network, and resolved identity; only composition treatment derivatives may differ.",
                response_model_drift_warning: None,
                attribution,
                attribution_note,
                resource_envelope_caveat: None,
            });
        }
    }

    // Backlog 971: a LOCKED judge's score must not back a trusted comparison
    // or feed a findings-journal signal. Refused structurally here — `paired`
    // stays `None`, so `finding_from_comparison`'s `comparison.paired.as_ref()?`
    // makes emitting a Signal finding from this comparison impossible, not
    // merely discouraged by a note string.
    if !left_run.trusted || !right_run.trusted {
        return Ok(ConfigComparison {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            benchmark: benchmark.to_string(),
            left_query: left.to_string(),
            right_query: right.to_string(),
            left: left_run,
            right: right_run,
            delta_point: None,
            common_tasks: 0,
            paired: None,
            resolution: None,
            class_breakdowns: Vec::new(),
            comparison_kind: "untrusted_run_refused",
            note: "Refused: at least one run's judge calibration is locked (untrusted) — a locked judge's score cannot back a trusted comparison or findings-journal signal (backlog 971). See left.trusted/right.trusted.",
            response_model_drift_warning: None,
            attribution,
            attribution_note,
            resource_envelope_caveat: None,
        });
    }

    // Backlog 974: under `strict`, a multi-axis (unattributable) comparison
    // is refused the same structural way an untrusted run is — no `paired`
    // for a findings journal to read as a signal.
    if strict && attribution == "config_delta" {
        return Ok(ConfigComparison {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            benchmark: benchmark.to_string(),
            left_query: left.to_string(),
            right_query: right.to_string(),
            left: left_run,
            right: right_run,
            delta_point: None,
            common_tasks: 0,
            paired: None,
            resolution: None,
            class_breakdowns: Vec::new(),
            comparison_kind: "attribution_refused",
            note: "Refused under --strict: this comparison spans more than one identity axis and is unattributable to any single one of them. See attribution_note.",
            response_model_drift_warning: None,
            attribution,
            attribution_note,
            resource_envelope_caveat: None,
        });
    }

    if left_run.runner_kind == "key_recall" && right_run.runner_kind == "key_recall" {
        let delta_point = match (left_run.point, right_run.point) {
            (Some(left), Some(right)) => Some(right - left),
            _ => None,
        };
        return Ok(ConfigComparison {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            benchmark: benchmark.to_string(),
            left_query: left.to_string(),
            right_query: right.to_string(),
            left: left_run,
            right: right_run,
            delta_point,
            common_tasks: 0,
            paired: None,
            resolution: None,
            class_breakdowns: Vec::new(),
            comparison_kind: "key_recall_descriptive_delta",
            note: "Continuous pr_review_key_recall delta only; key_recall task rows are not paired with McNemar or pass^k outcomes.",
            response_model_drift_warning: None,
            attribution,
            attribution_note,
            resource_envelope_caveat: None,
        });
    }
    let delta_point = match (left_run.point, right_run.point) {
        (Some(left), Some(right)) => Some(right - left),
        _ => None,
    };

    let left_tasks = query_prompt_tasks(&conn, &left_run.run_id)?;
    let right_tasks = query_prompt_tasks(&conn, &right_run.run_id)?;
    if let Some(incompatibility) = prompt_metric_incompatibility(&left_tasks, &right_tasks) {
        let incompatibility_detail = match attribution_note.as_deref() {
            Some(attribution) => format!("{incompatibility} Attribution context: {attribution}"),
            None => incompatibility,
        };
        return Ok(ConfigComparison {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            benchmark: benchmark.to_string(),
            left_query: left.to_string(),
            right_query: right.to_string(),
            left: left_run,
            right: right_run,
            delta_point: None,
            common_tasks: 0,
            paired: None,
            resolution: None,
            class_breakdowns: Vec::new(),
            comparison_kind: "pass_k_incompatible",
            note: "Refused incompatible McNemar pairing: pass^k metric identity and k must match exactly. See attribution_note for the observed identities.",
            response_model_drift_warning: None,
            attribution,
            attribution_note: Some(incompatibility_detail),
            resource_envelope_caveat: None,
        });
    }
    let (mut paired, mut common_tasks) = match paired_mcnemar(&left_tasks, &right_tasks, alpha) {
        Some((outcome, n)) => (Some(outcome), n),
        None => (None, 0),
    };
    let class_breakdowns = compare_by_class(&left_tasks, &right_tasks, alpha);

    // No shared prompt-task rows (e.g. both runs are `harbor_task` runs,
    // which carry no prompt_task_results rows): fall back to Harbor's own
    // per-task rows over the same generalized join, rather than dropping to
    // the unpaired descriptive delta when a real paired comparison exists.
    let mut used_harbor_tasks = false;
    if paired.is_none() {
        let left_harbor_tasks = query_harbor_tasks(&conn, &left_run.run_id)?;
        let right_harbor_tasks = query_harbor_tasks(&conn, &right_run.run_id)?;
        if let Some((outcome, n)) = paired_mcnemar(&left_harbor_tasks, &right_harbor_tasks, alpha) {
            paired = Some(outcome);
            common_tasks = n;
            used_harbor_tasks = true;
        }
    }

    let (comparison_kind, note): (&'static str, &'static str) = match (paired.is_some(), used_harbor_tasks) {
        (true, true) => (
            "paired_mcnemar",
            "Paired McNemar comparison over Harbor task outcomes common to both runs; see paired.verdict for the noise-floor decision.",
        ),
        (true, false) => (
            "paired_mcnemar",
            "Paired McNemar comparison over per-task outcomes common to both runs (prompt tasks or pass^k task consistency); see paired.verdict for the noise-floor decision.",
        ),
        (false, _) => (
            "latest_unpaired_descriptive_delta",
            "This compares the latest matching run per config/model and does not assert statistical significance.",
        ),
    };

    let resolution = paired
        .as_ref()
        .map(|outcome| resolve_power(outcome, common_tasks, alpha));

    // Backlog 973: "the same requested slug" only applies when both sides
    // actually named the same model — comparing two genuinely different
    // models is not drift, it's the comparison's whole point.
    let response_model_drift_warning = match (&left_run.model, &right_run.model) {
        (Some(left_model), Some(right_model)) if left_model == right_model => {
            match (&left_run.response_model, &right_run.response_model) {
                (Some(left_rm), Some(right_rm)) if left_rm != right_rm => Some(format!(
                    "Response model drift detected for {left_model:?}: left run saw \
                         {left_rm:?}, right run saw {right_rm:?} — the provider may have \
                         silently changed the model behind this slug between the two runs."
                )),
                _ => None,
            }
        }
        _ => None,
    };

    let resource_envelope_caveat = resource_envelope_caveat(&left_run, &right_run, delta_point);

    Ok(ConfigComparison {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        benchmark: benchmark.to_string(),
        left_query: left.to_string(),
        right_query: right.to_string(),
        left: left_run,
        right: right_run,
        delta_point,
        common_tasks,
        paired,
        resolution,
        class_breakdowns,
        comparison_kind,
        note,
        response_model_drift_warning,
        attribution,
        attribution_note,
        resource_envelope_caveat,
    })
}

/// Input rows grouped by one census cell before rendering.
fn attribution_for(left_run: &StoredRun, right_run: &StoredRun) -> (&'static str, Option<String>) {
    let mut differing = Vec::new();
    let model_changed = left_run.model != right_run.model
        || harbor_identity_value(&left_run.config_id, "model_requested")
            != harbor_identity_value(&right_run.config_id, "model_requested")
        || harbor_identity_value(&left_run.config_id, "model_resolved")
            != harbor_identity_value(&right_run.config_id, "model_resolved");
    let effort_changed = harbor_identity_value(&left_run.config_id, "reasoning_effort")
        != harbor_identity_value(&right_run.config_id, "reasoning_effort")
        || harbor_identity_value(&left_run.config_id, "effort_resolved")
            != harbor_identity_value(&right_run.config_id, "effort_resolved");
    if model_changed {
        differing.push("model");
    }
    if left_run.harness != right_run.harness {
        differing.push("harness");
    }
    if effort_changed {
        differing.push("effort");
    }
    if harbor_identity_value(&left_run.config_id, "composition")
        != harbor_identity_value(&right_run.config_id, "composition")
    {
        differing.push("composition");
    }
    if left_run.tool_allowlist != right_run.tool_allowlist {
        differing.push("tool_allowlist");
    }
    if left_run.scoring_id != right_run.scoring_id {
        differing.push("scoring");
    }
    if system_prompt_hash(&left_run.config_id) != system_prompt_hash(&right_run.config_id) {
        differing.push("system_prompt");
    }
    for (key, label) in [
        ("harbor_version", "harbor_version"),
        ("network_authority", "network_authority"),
        ("agent_kwargs_base_digest", "agent_kwargs_base_digest"),
        ("agent_allowed_hosts_digest", "agent_allowed_hosts_digest"),
        ("retry_policy_digest", "retry_policy_digest"),
        ("task_set_digest", "task_set_digest"),
        ("task_set_size", "task_set_size"),
    ] {
        if harbor_identity_value(&left_run.config_id, key)
            != harbor_identity_value(&right_run.config_id, key)
        {
            differing.push(label);
        }
    }
    match differing.as_slice() {
        ["model"] => ("model_delta", None),
        ["harness"] => ("harness_delta", None),
        ["effort"] => ("effort_delta", None),
        ["composition"] => ("composition_delta", None),
        ["system_prompt"] => ("prompt_delta", None),
        [] => (
            "config_delta",
            Some("Unattributable: the compared runs have identical identity axes.".to_string()),
        ),
        axes => (
            "config_delta",
            Some(format!("Unattributable axes differ: {}.", axes.join(", "))),
        ),
    }
}

fn system_prompt_hash(config_id: &str) -> &str {
    config_id
        .split_once(":prompt=")
        .and_then(|(_, rest)| {
            rest.split_once(":scoring=")
                .or_else(|| rest.split_once(":harness="))
                .or_else(|| rest.split_once(":tools="))
                .map(|(hash, _)| hash)
                .or(Some(rest))
        })
        .unwrap_or("")
}
fn harbor_identity_value(config_id: &str, key: &str) -> Option<String> {
    let payload = config_id.split_once(":json=")?.1;
    serde_json::from_str::<BTreeMap<String, String>>(payload)
        .ok()?
        .remove(key)
}

/// Backlog 974: Anthropic's infrastructure-noise finding (Feb 2026) — a
/// container's CPU/RAM headroom-vs-limit configuration ALONE produced a 6
/// percentage-point swing (p<0.01) on Terminal-Bench 2.0, larger than the
/// gap between top models — applies only to env-backed (`harbor_task`)
/// comparisons. A declared-and-differing envelope on both sides is a direct
/// mismatch; an undeclared envelope on either side means the comparison
/// never controlled for infra at all, which only matters when the delta is
/// small enough that infra noise alone could plausibly explain it.
fn resource_envelope_caveat(
    left_run: &StoredRun,
    right_run: &StoredRun,
    delta_point: Option<f64>,
) -> Option<String> {
    let env_backed =
        left_run.runner_kind == "harbor_task" || right_run.runner_kind == "harbor_task";
    if !env_backed {
        return None;
    }
    match (&left_run.resource_envelope, &right_run.resource_envelope) {
        (Some(left), Some(right)) if left != right => Some(format!(
            "Resource-envelope mismatch between these two runs ({left:?} vs {right:?}): \
             container CPU/RAM headroom-vs-limit configuration ALONE produced a 6 percentage-\
             point swing (p<0.01) on Terminal-Bench 2.0 — larger than top-model gaps (Anthropic, \
             Feb 2026). This delta may reflect infra differences, not agent/model differences."
        )),
        (Some(_), Some(_)) => None,
        _ => {
            let small_delta = delta_point.map(|delta| delta.abs() < 0.03).unwrap_or(false);
            small_delta.then(|| {
                "No resource envelope declared for this env-backed comparison, and the observed \
                 delta is under 3 percentage points — Anthropic (Feb 2026) found infra noise \
                 (container CPU/RAM headroom-vs-limit) alone can produce a 6pp swing, larger \
                 than this delta. Treat this result with skepticism absent infra control."
                    .to_string()
            })
        }
    }
}

/// One benchmark's cross-axis pivot: the latest stored run per model,
/// optionally narrowed to one harness — "this benchmark, this harness,
/// across all models" (backlog 027).
#[derive(Debug, Serialize)]
pub struct PivotView {
    pub schema_version: &'static str,
    pub db: String,
    pub benchmark: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// One row per distinct model recorded for this benchmark (and harness,
    /// when narrowed), each holding that model's most recent run.
    pub rows: Vec<PivotRow>,
}

/// One model's latest run within a [`PivotView`].
#[derive(Debug, Clone, Serialize)]
pub struct PivotRow {
    /// `None` when the run's evidence never recorded a model (e.g. a
    /// deterministic key_recall run over a candidate id instead).
    pub model: Option<String>,
    pub latest_run: StoredRun,
}

/// Pivot one benchmark across every model that has a stored run, keeping
/// only the most recent run per model — optionally narrowed to runs
/// recorded under one `harness`. Rows are grouped in Rust (not SQL `GROUP
/// BY`) the same way [`compare_by_class`] groups per-task rows: read once in
/// `created_at_unix_ms DESC` order and keep the first (i.e. latest) row seen
/// per model, so the exact same tie-break (`created_at_unix_ms DESC, run_id
/// DESC`) [`latest_for_config`] uses applies here per model instead of per
/// config.
pub fn pivot_by_model(db_path: &Path, benchmark: &str, harness: Option<&str>) -> Result<PivotView> {
    let conn = open_initialized(db_path)?;
    let mut stmt = conn
        .prepare(
            "SELECT run_id, invocation_id, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric,
                successes, n, point, lower, upper, confidence, score_method,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
                stage_manifest_digest, task_set_digest, comparison_task_digest, task_set_size,
                retry_policy_digest, agent_kwargs_base_digest, cell_status
             FROM run_records
             WHERE benchmark_id = ?1 AND (?2 IS NULL OR harness = ?2)
             ORDER BY created_at_unix_ms DESC, run_id DESC",
        )
        .context("preparing pivot query")?;
    let runs = stmt
        .query_map(params![benchmark, harness], row_to_stored_run)
        .context("querying pivot rows")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading pivot rows")?;

    let mut seen_models: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for run in runs {
        let key = run.model.clone().unwrap_or_default();
        if seen_models.insert(key) {
            rows.push(PivotRow {
                model: run.model.clone(),
                latest_run: run,
            });
        }
    }

    Ok(PivotView {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        benchmark: benchmark.to_string(),
        harness: harness.map(str::to_string),
        rows,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptMetricIdentity {
    metric: String,
    k: u64,
}

fn normalized_prompt_metric(
    tasks: &[StoredPromptTask],
    side: &str,
) -> std::result::Result<Option<PromptMetricIdentity>, String> {
    let mut expected: Option<Option<PromptMetricIdentity>> = None;
    for task in tasks.iter().filter(|task| task.quality_eligible) {
        let identity = match (&task.pass_metric, task.pass_k) {
            (None, None)
                if task
                    .evidence_json
                    .get("pass_k_all_trials_matched")
                    .is_some() =>
            {
                return Err(format!(
                    "{side} task {:?} is a legacy pass^k outcome without normalized pass_metric/pass_k; its k is unknown and cannot be paired safely",
                    task.task_id
                ));
            }
            (None, None) => None,
            (Some(metric), Some(k)) if !metric.trim().is_empty() && k >= 2 => {
                Some(PromptMetricIdentity {
                    metric: metric.clone(),
                    k,
                })
            }
            (Some(metric), Some(k)) => {
                return Err(format!(
                    "{side} task {:?} has malformed pass^k identity metric={metric:?}, k={k}; metric must be non-empty and k must be at least 2",
                    task.task_id
                ));
            }
            (metric, k) => {
                return Err(format!(
                    "{side} task {:?} has partial pass^k identity metric={metric:?}, k={k:?}; both metric and k are required together",
                    task.task_id
                ));
            }
        };
        match &expected {
            None => expected = Some(identity),
            Some(existing) if existing != &identity => {
                return Err(format!(
                    "{side} task rows contain inconsistent pass^k metric/k identities"
                ));
            }
            _ => {}
        }
    }
    Ok(expected.flatten())
}

fn prompt_metric_identity_label(identity: &Option<PromptMetricIdentity>) -> String {
    match identity {
        Some(identity) => format!("{} at k={}", identity.metric, identity.k),
        None => "ordinary task outcome with null pass_metric/pass_k".to_string(),
    }
}

fn prompt_metric_incompatibility(
    left: &[StoredPromptTask],
    right: &[StoredPromptTask],
) -> Option<String> {
    if left.is_empty() || right.is_empty() {
        return None;
    }
    let left_identity = match normalized_prompt_metric(left, "left") {
        Ok(identity) => identity,
        Err(reason) => return Some(reason),
    };
    let right_identity = match normalized_prompt_metric(right, "right") {
        Ok(identity) => identity,
        Err(reason) => return Some(reason),
    };
    (left_identity != right_identity).then(|| {
        format!(
            "left uses {}; right uses {}",
            prompt_metric_identity_label(&left_identity),
            prompt_metric_identity_label(&right_identity)
        )
    })
}

/// McNemar outcome over canonical task identities common to both sides, or
/// `None` when either side is empty or the two share no task identity.
/// Generic over [`TaskOutcome`] so prompt and Harbor task rows share one
/// pairing implementation without duplicating runner-specific logic.
fn paired_mcnemar<T: TaskOutcome>(
    left: &[T],
    right: &[T],
    alpha: f64,
) -> Option<(McnemarOutcome, usize)> {
    if left.is_empty() || right.is_empty() {
        return None;
    }
    let right_by_task: HashMap<(&str, Option<&str>), bool> = right
        .iter()
        .filter_map(|task| {
            task.passed()
                .map(|passed| ((task.task_id(), task.comparison_task_digest()), passed))
        })
        .collect();

    let mut b: u64 = 0; // left passed, right failed
    let mut c: u64 = 0; // left failed, right passed
    let mut common = 0usize;
    for task in left {
        let Some(left_passed) = task.passed() else {
            continue;
        };
        let Some(&right_passed) =
            right_by_task.get(&(task.task_id(), task.comparison_task_digest()))
        else {
            continue;
        };
        common += 1;
        match (left_passed, right_passed) {
            (true, false) => b += 1,
            (false, true) => c += 1,
            _ => {}
        }
    }
    if common == 0 {
        return None;
    }

    let cmp = PairedComparison::mcnemar(b, c);
    Some((
        McnemarOutcome {
            b: cmp.b,
            c: cmp.c,
            statistic: cmp.statistic,
            p_value: cmp.p_value,
            verdict: cmp.verdict(alpha),
        },
        common,
    ))
}

fn compare_by_class(
    left: &[StoredPromptTask],
    right: &[StoredPromptTask],
    alpha: f64,
) -> Vec<ClassComparison> {
    let mut classes: BTreeMap<String, (Vec<&StoredPromptTask>, Vec<&StoredPromptTask>)> =
        BTreeMap::new();
    for task in left.iter().filter(|task| task.quality_eligible) {
        classes
            .entry(task_class(task).to_string())
            .or_default()
            .0
            .push(task);
    }
    for task in right.iter().filter(|task| task.quality_eligible) {
        classes
            .entry(task_class(task).to_string())
            .or_default()
            .1
            .push(task);
    }

    classes
        .into_iter()
        .map(|(class, (left_tasks, right_tasks))| {
            let left_successes = left_tasks.iter().filter(|task| task.passed).count() as u64;
            let right_successes = right_tasks.iter().filter(|task| task.passed).count() as u64;
            let left_n = left_tasks.len() as u64;
            let right_n = right_tasks.len() as u64;
            let left_point = proportion_point(left_successes, left_n);
            let right_point = proportion_point(right_successes, right_n);
            let delta_point = match (left_point, right_point) {
                (Some(left), Some(right)) => Some(right - left),
                _ => None,
            };
            let (paired, common_tasks) = match paired_mcnemar(&left_tasks, &right_tasks, alpha) {
                Some((outcome, n)) => (Some(outcome), n),
                None => (None, 0),
            };
            let resolution = paired
                .as_ref()
                .map(|outcome| resolve_power(outcome, common_tasks, alpha));
            ClassComparison {
                class,
                left_successes,
                left_n,
                left_point,
                right_successes,
                right_n,
                right_point,
                delta_point,
                common_tasks,
                paired,
                resolution,
            }
        })
        .collect()
}

fn task_class(task: &StoredPromptTask) -> &str {
    task.class.as_deref().unwrap_or("unclassified")
}

fn proportion_point(successes: u64, n: u64) -> Option<f64> {
    if n == 0 {
        None
    } else {
        Some(successes as f64 / n as f64)
    }
}

struct MaterializedRecord {
    run_record: Value,
    evaluation_card: Value,
}

/// Classify one ordinary execution exactly once from typed runner state.
/// Optional report metadata is not an input to status, failure, or eligibility.
pub(crate) fn ordinary_terminal_outcome(input: OrdinaryTerminalInput<'_>) -> TerminalOutcome {
    let OrdinaryTerminalInput {
        eval,
        reliability,
        allowed_for_quality,
        observed_model_provider,
        observed_model_name,
        observed_reasoning_effort,
        observed_harness_name,
        observed_harness_version,
        observed_composition,
        judge_calibration_status,
        usage,
        decision,
    } = input;
    let has_reliability = reliability.is_some();
    let has_score = eval.score.n > 0 && eval.score.point.is_some();
    let quality_eligible = has_score && !has_reliability && allowed_for_quality;
    let mut outcome = match reliability {
        Some((class, code, retryable)) => {
            (if crucible_core::harbor_reliability_is_runtime(&class, &code, retryable) {
                TerminalOutcome::failed(class, code, Some(retryable))
            } else {
                TerminalOutcome::invalid(class, code, Some(retryable))
            })
            .expect("ordinary reliability classification must be valid")
        }
        None if !has_score => TerminalOutcome::completed_unknown(),
        None => {
            let score = ScoreFields {
                metric: Some(eval.score.metric.to_string()),
                successes: Some(eval.score.successes),
                sample_size: Some(eval.score.n),
                point: eval.score.point,
                lower: Some(eval.score.lower),
                upper: Some(eval.score.upper),
                confidence: Some(eval.score.confidence),
                interval_method: Some(eval.score.method.to_string()),
            };
            (if eval.score.successes == eval.score.n {
                TerminalOutcome::completed_pass(score, quality_eligible)
            } else {
                TerminalOutcome::completed_fail(score, quality_eligible)
            })
            .expect("ordinary score classification must be valid")
        }
    };
    outcome.observed_model_provider = observed_model_provider;
    outcome.observed_model_name = observed_model_name;
    outcome.observed_reasoning_effort = observed_reasoning_effort;
    outcome.observed_harness_name = observed_harness_name;
    outcome.observed_harness_version = observed_harness_version;
    outcome.observed_composition = observed_composition;
    outcome.judge_calibration_status = judge_calibration_status;
    outcome.usage = usage;
    outcome.decision = decision;
    outcome
}

fn row_to_stored_run(row: &Row<'_>) -> rusqlite::Result<StoredRun> {
    let tool_allowlist_json: Option<String> = row.get(22)?;
    Ok(StoredRun {
        run_id: row.get(0)?,
        failure_class: None,
        failure_stage: None,
        failure_code: None,
        invocation_id: row.get(1)?,
        benchmark_id: row.get(2)?,
        title: row.get(3)?,
        runner_kind: row.get(4)?,
        config_id: row.get(5)?,
        provider: row.get(6)?,
        model: row.get(7)?,
        created_at_unix_ms: row.get(8)?,
        output_dir: row.get(9)?,
        run_report: row.get(10)?,
        evidence_path: row.get(11)?,
        spec_path: row.get(12)?,
        score_metric: row.get(13)?,
        successes: i64_to_u64(row.get(14)?),
        n: i64_to_u64(row.get(15)?),
        point: row.get(16)?,
        lower: row.get(17)?,
        upper: row.get(18)?,
        confidence: row.get(19)?,
        method: row.get(20)?,
        harness: row.get(21)?,
        tool_allowlist: parse_tool_allowlist(tool_allowlist_json.as_deref()),
        trace_path: row.get(23)?,
        trusted: row.get::<_, i64>(24)? != 0,
        response_model: row.get(25)?,
        scoring_id: row.get(26)?,
        resource_envelope: row
            .get::<_, Option<String>>(27)?
            .and_then(|json| serde_json::from_str(&json).ok()),
        git_sha: row.get(28)?,
        repo: row.get(29)?,
        cell_id: row.get(30)?,
        cell_run_id: row.get(31)?,
        stage_manifest_digest: row.get(32)?,
        task_set_digest: row.get(33)?,
        comparison_task_digest: row.get(34)?,
        task_set_size: opt_i64_to_u64(row.get(35)?),
        retry_policy_digest: row.get(36)?,
        agent_kwargs_base_digest: row.get(37)?,
        cell_status: row.get(38)?,
    })
}

/// Parse a stored `tool_allowlist` JSON-array-string column back into a
/// `Vec<String>`. `None`, an empty column, or malformed JSON all yield an
/// empty vec — a run predating backlog 027 has no tool allowlist recorded,
/// not a corrupt one.
fn parse_tool_allowlist(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .unwrap_or_default()
}

fn query_artifacts(conn: &Connection, run_id: &str) -> Result<Vec<StoredArtifact>> {
    let mut stmt = conn
        .prepare(
            "SELECT path, kind FROM run_artifacts
             WHERE run_id = ?1
             ORDER BY path",
        )
        .context("preparing artifact query")?;
    let artifacts = stmt
        .query_map(params![run_id], |row| {
            Ok(StoredArtifact {
                path: row.get(0)?,
                kind: row.get(1)?,
            })
        })
        .context("querying artifacts")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading artifact rows")?;
    Ok(artifacts)
}

fn query_prompt_tasks(conn: &Connection, run_id: &str) -> Result<Vec<StoredPromptTask>> {
    let mut stmt = conn
        .prepare(
            "SELECT task_id, task_class, passed, quality_eligible, latency_ms, response_id, requested_model,
                response_model, prompt_hash, rubric_hash, pass_metric, pass_k, tracked_results_json,
                prompt_tokens, completion_tokens, total_tokens, cost_usd, output_text,
                evidence_json
             FROM prompt_task_results
             WHERE run_id = ?1
             ORDER BY task_id",
        )
        .context("preparing prompt task query")?;
    let tasks = stmt
        .query_map(params![run_id], |row| {
            let tracked_results_json: String = row.get(12)?;
            let evidence_json: String = row.get(18)?;
            Ok(StoredPromptTask {
                task_id: row.get(0)?,
                class: row.get(1)?,
                pass_metric: row.get(10)?,
                pass_k: opt_i64_to_u64(row.get(11)?),
                passed: row.get::<_, i64>(2)? != 0,
                quality_eligible: row.get::<_, i64>(3)? != 0,
                latency_ms: opt_i64_to_u64(row.get(4)?),
                response_id: row.get(5)?,
                requested_model: row.get(6)?,
                response_model: row.get(7)?,
                prompt_hash: row.get(8)?,
                rubric_hash: row.get(9)?,
                tracked_results: serde_json::from_str(&tracked_results_json)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
                input_units: opt_i64_to_u64(row.get(13)?),
                output_units: opt_i64_to_u64(row.get(14)?),
                total_units: opt_i64_to_u64(row.get(15)?),
                cost_usd: row.get(16)?,
                output_text: row.get(17)?,
                evidence_json: serde_json::from_str(&evidence_json)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
            })
        })
        .context("querying prompt tasks")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading prompt task rows")?;
    Ok(tasks)
}

fn query_harbor_tasks(conn: &Connection, run_id: &str) -> Result<Vec<StoredHarborTask>> {
    let mut stmt = conn
        .prepare(
            "SELECT task_id, task_digest, comparison_task_digest, passed, reward, reward_breakdown_json, agent_name,
                harbor_task_ref, latency_ms, verifier_summary, artifacts_json,
                quality_eligible, reliability_failure_json, evidence_json
             FROM harbor_task_results
             WHERE run_id = ?1
             ORDER BY task_id",
        )
        .context("preparing harbor task query")?;
    let tasks = stmt
        .query_map(params![run_id], |row| {
            let reward_breakdown_json: String = row.get(5)?;
            let artifacts_json: String = row.get(10)?;
            let quality_eligible = row.get::<_, i64>(11)? != 0;
            let reliability_failure_json: Option<String> = row.get(12)?;
            let evidence_json: String = row.get(13)?;
            let reliability_failure = reliability_failure_json
                .map(|json| serde_json::from_str(&json))
                .transpose()
                .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
            Ok(StoredHarborTask {
                task_id: row.get(0)?,
                task_digest: row.get(1)?,
                comparison_task_digest: row.get(2)?,
                quality_eligible,
                passed: quality_eligible
                    .then(|| row.get::<_, i64>(3).map(|value| value != 0))
                    .transpose()?,
                reward: quality_eligible.then(|| row.get(4)).transpose()?,
                reward_breakdown_json: serde_json::from_str(&reward_breakdown_json)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
                reliability_failure,
                agent_name: row.get(6)?,
                harbor_task_ref: row.get(7)?,
                latency_ms: opt_i64_to_u64(row.get(8)?),
                verifier_summary: row.get(9)?,
                artifacts: serde_json::from_str(&artifacts_json)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
                evidence_json: serde_json::from_str(&evidence_json)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?,
            })
        })
        .context("querying harbor tasks")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading harbor task rows")?;
    Ok(tasks)
}

fn query_census_receipts(conn: &Connection, run_id: &str) -> Result<Vec<Value>> {
    let mut statement = conn
        .prepare(
            "SELECT receipt_json FROM harness_census_receipts
             WHERE crucible_run_id = ?1 OR cell_run_id = ?1
             ORDER BY created_at_unix_ms, task_id, crucible_run_id",
        )
        .context("preparing census receipt query")?;
    let rows = statement
        .query_map(params![run_id], |row| row.get::<_, String>(0))
        .context("querying census receipts")?;
    rows.map(|row| {
        let json = row.context("reading census receipt")?;
        serde_json::from_str(&json).context("parsing census receipt JSON")
    })
    .collect()
}

fn query_census_receipt(conn: &Connection, run_id: &str) -> Result<Option<Value>> {
    Ok(query_census_receipts(conn, run_id)?.into_iter().next())
}

fn query_exchange_references(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<StoredExchangeReference>> {
    let mut stmt = conn
        .prepare(
            "SELECT e.record_id, e.exchange_id, c.request_ref, c.result_ref
             FROM harness_census_receipts c
             JOIN runner_exchange_records e ON e.record_id = c.exchange_record_id
             WHERE c.crucible_run_id = ?1 OR c.cell_run_id = ?1
             ORDER BY e.record_id",
        )
        .context("preparing census exchange reference query")?;
    let rows = stmt
        .query_map(params![run_id], |row| {
            Ok(StoredExchangeReference {
                record_id: row.get(0)?,
                exchange_id: row.get(1)?,
                request_ref: row.get(2)?,
                result_ref: row.get(3)?,
            })
        })
        .context("querying census exchange references")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("reading census exchange references");
    rows
}

fn query_materialization(conn: &Connection, run_id: &str) -> Result<Option<MaterializedRecord>> {
    let materialization = conn
        .query_row(
            "SELECT run_record_json, evaluation_card_json
             FROM run_record_materializations
             WHERE run_id = ?1",
            params![run_id],
            |row| {
                let run_record_json: String = row.get(0)?;
                let evaluation_card_json: String = row.get(1)?;
                Ok((run_record_json, evaluation_card_json))
            },
        )
        .optional()
        .context("querying durable run record")?;
    materialization
        .map(|(run_record_json, evaluation_card_json)| {
            Ok(MaterializedRecord {
                run_record: serde_json::from_str(&run_record_json)
                    .context("parsing stored run record JSON")?,
                evaluation_card: serde_json::from_str(&evaluation_card_json)
                    .context("parsing stored evaluation card JSON")?,
            })
        })
        .transpose()
}

fn latest_for_config(conn: &Connection, benchmark: &str, config: &str) -> Result<StoredRun> {
    conn.query_row(
        "SELECT run_id, invocation_id, benchmark_id, title, runner_kind,
            config_id, provider, model, created_at_unix_ms, output_dir,
            run_report_path, evidence_path, spec_path, score_metric,
            successes, n, point, lower, upper, confidence, score_method,
            harness, tool_allowlist, trace_path, trusted, response_model,
            scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
            stage_manifest_digest, task_set_digest, comparison_task_digest, task_set_size,
            retry_policy_digest, agent_kwargs_base_digest, cell_status
         FROM run_records
         WHERE benchmark_id = ?1 AND (config_id = ?2 OR model = ?2 OR substr(config_id, 1, length(?2 || ':execution=')) = ?2 || ':execution=')
         ORDER BY created_at_unix_ms DESC, run_id DESC
         LIMIT 1",
        params![benchmark, config],
        row_to_stored_run,
    )
    .optional()
    .context("querying latest run for config")?
    .with_context(|| format!("no stored run matched config/model {config:?}"))
}

fn now_unix_ms() -> Result<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?;
    i64::try_from(duration.as_millis()).context("current timestamp exceeds i64")
}

fn to_i64<T>(value: T) -> Result<i64>
where
    T: TryInto<i64>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    value.try_into().context("integer value exceeds i64")
}

fn opt_i64(value: Option<u64>) -> Result<Option<i64>> {
    value.map(to_i64).transpose()
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn opt_i64_to_u64(value: Option<i64>) -> Option<u64> {
    value.and_then(|value| u64::try_from(value).ok())
}
fn is_true(value: &bool) -> bool {
    *value
}

pub(crate) fn stable_hash_bytes<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        for byte in part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("fnv1a64:{hash:016x}")
}

pub(crate) fn rfc3339_millis(timestamp: OffsetDateTime) -> String {
    let timestamp = timestamp.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        timestamp.year(),
        timestamp.month() as u8,
        timestamp.day(),
        timestamp.hour(),
        timestamp.minute(),
        timestamp.second(),
        timestamp.millisecond()
    )
}

/// Parse a `--since`/`--until` bound: an RFC3339 timestamp
/// (`2026-07-01T00:00:00Z`) or a bare date (`2026-07-01`, taken as UTC
/// midnight), into Unix milliseconds.
pub fn parse_timestamp_bound(raw: &str) -> Result<i64> {
    let timestamp = OffsetDateTime::parse(raw, &Rfc3339).or_else(|_| {
        OffsetDateTime::parse(&format!("{raw}T00:00:00Z"), &Rfc3339)
            .with_context(|| format!("invalid timestamp {raw:?}; expected RFC3339 or YYYY-MM-DD"))
    })?;
    i64::try_from(timestamp.unix_timestamp_nanos() / 1_000_000)
        .context("timestamp exceeds i64 milliseconds")
}

#[cfg(test)]
mod tests;
