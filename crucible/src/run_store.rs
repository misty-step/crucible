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
mod tests {
    use super::*;
    use crate::eval_run::{Score, RUN_REPORT_SCHEMA};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crucible-run-store-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    // ---- factory-fleet ff-s1: CRUCIBLE_DB central-ledger env -----------
    //
    // `default_db_path` reads process-global env, and `cargo test` runs this
    // crate's tests in parallel within one process (same concern `canary.rs`'s
    // own `ENV_LOCK` documents) -- serialize every test that touches
    // `CRUCIBLE_DB` on this lock so no other thread ever observes a torn env
    // mid-test.
    static CRUCIBLE_DB_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn default_db_path_resolves_env_set_unset_and_empty_in_precedence_order() {
        let _guard = CRUCIBLE_DB_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
        unsafe {
            std::env::remove_var("CRUCIBLE_DB");
        }
        assert_eq!(
            default_db_path(),
            PathBuf::from(DEFAULT_DB_PATH),
            "unset CRUCIBLE_DB falls back to the compiled-in default"
        );

        // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
        unsafe {
            std::env::set_var("CRUCIBLE_DB", "");
        }
        assert_eq!(
            default_db_path(),
            PathBuf::from(DEFAULT_DB_PATH),
            "an empty CRUCIBLE_DB is treated as unset, not a literal empty path"
        );

        // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
        unsafe {
            std::env::set_var("CRUCIBLE_DB", "/tmp/ff-s1-proof.sqlite");
        }
        assert_eq!(
            default_db_path(),
            PathBuf::from("/tmp/ff-s1-proof.sqlite"),
            "a set, non-empty CRUCIBLE_DB wins over the compiled-in default"
        );

        // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
        unsafe {
            std::env::remove_var("CRUCIBLE_DB");
        }
    }

    // ---- factory-fleet ff-s1: run provenance (git_sha/repo) -------------

    /// Runs `git <args>` in `dir` with `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM`
    /// pointed at `/dev/null` for every call (not just `init`) -- so this test
    /// never reads, and cannot hang on, the operator's real global git config
    /// (e.g. `commit.gpgsign = true` waiting on a passphrase).
    fn run_git_in(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} in {} failed", dir.display());
    }

    /// A throwaway git checkout with one commit and a per-test local
    /// identity, isolated from the operator's real git config (see
    /// `run_git_in`).
    fn init_scratch_git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).expect("create scratch repo dir");
        run_git_in(dir, &["init", "--quiet"]);
        for (key, value) in [
            ("user.email", "ff-s1@example.test"),
            ("user.name", "ff-s1 test"),
        ] {
            run_git_in(dir, &["config", key, value]);
        }
        std::fs::write(dir.join("README.md"), "scratch fixture repo\n").expect("write readme");
        run_git_in(dir, &["add", "README.md"]);
        run_git_in(dir, &["commit", "--quiet", "-m", "initial commit"]);
    }

    fn git_head_sha(dir: &Path) -> String {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .expect("git rev-parse HEAD");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("git sha is utf8")
            .trim()
            .to_string()
    }

    #[test]
    fn git_provenance_resolves_sha_and_repo_inside_a_git_checkout() {
        let root = temp_dir("git-provenance-inside");
        init_scratch_git_repo(&root);
        let expected_sha = git_head_sha(&root);
        let expected_repo = root
            .file_name()
            .expect("scratch repo dir has a name")
            .to_string_lossy()
            .into_owned();

        let spec_path = root.join("spec.json").display().to_string();
        let (git_sha, repo) = git_provenance(Some(spec_path.as_str()));
        assert_eq!(git_sha, Some(expected_sha));
        assert_eq!(repo, Some(expected_repo));
    }

    #[test]
    fn git_provenance_uses_origin_name_across_worktree_directories() {
        let root = temp_dir("git-provenance-origin");
        init_scratch_git_repo(&root);
        run_git_in(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:misty-step/crucible.git",
            ],
        );
        let spec_path = root.join("spec.json").display().to_string();

        let (_, repo) = git_provenance(Some(spec_path.as_str()));
        assert_eq!(repo.as_deref(), Some("crucible"));
    }

    #[test]
    fn git_provenance_is_null_outside_a_git_checkout_and_for_no_spec_path() {
        let root = temp_dir("git-provenance-outside");
        // Deliberately NOT a git repo -- system temp dirs never are.
        let spec_path = root.join("spec.json").display().to_string();
        assert_eq!(git_provenance(Some(spec_path.as_str())), (None, None));
        assert_eq!(
            git_provenance(None),
            (None, None),
            "a built-in receipt run has no spec path at all"
        );
    }

    /// An integration-shaped test at this layer: persists a real run whose
    /// spec lives inside a fresh git checkout, and asserts the stored run
    /// carries that checkout's HEAD sha and repo name end to end through
    /// `persist_report` -> `show_run`/`list_runs` -- not just the isolated
    /// `git_provenance` helper above.
    #[test]
    fn persisted_run_carries_git_provenance_from_the_spec_directory() {
        let root = temp_dir("git-provenance-persist");
        init_scratch_git_repo(&root);
        let expected_sha = git_head_sha(&root);
        let expected_repo = root
            .file_name()
            .expect("scratch repo dir has a name")
            .to_string_lossy()
            .into_owned();

        let report = prompt_report(&root, "test/model-a", true);
        let db = root.join("runs.sqlite");
        persist_report(&db, &report).expect("persist report from inside a git checkout");

        let list = list_runs(&db, RunListFilter::default()).expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].git_sha, Some(expected_sha.clone()));
        assert_eq!(list.runs[0].repo, Some(expected_repo.clone()));

        let run_id = list.runs[0].run_id.clone();
        let detail = show_run(&db, &run_id).expect("show run");
        assert_eq!(detail.run.git_sha, Some(expected_sha));
        assert_eq!(detail.run.repo, Some(expected_repo));
    }

    /// Sibling case: a spec outside any git checkout persists fine and
    /// carries null provenance rather than failing or warning the run.
    #[test]
    fn persisted_run_carries_null_provenance_outside_a_git_checkout() {
        let root = temp_dir("git-provenance-persist-outside");
        let report = prompt_report(&root, "test/model-a", true);
        let db = root.join("runs.sqlite");
        persist_report(&db, &report).expect("persist report outside a git checkout");

        let list = list_runs(&db, RunListFilter::default()).expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].git_sha, None);
        assert_eq!(list.runs[0].repo, None);
    }

    // ---- factory-fleet ff-s1: additive migration for git_sha/repo -------

    /// A ledger created by code that predates `git_sha`/`repo` (this crate's
    /// full additive-migration history up to but not including this ticket)
    /// must still open, and its pre-existing rows must read back with `NULL`
    /// provenance rather than failing -- the same guarantee every earlier
    /// `ensure_column` addition (harness, trusted, response_model, ...) already
    /// carries.
    #[test]
    fn opening_a_ledger_that_predates_git_provenance_backfills_null_columns() {
        let root = temp_dir("git-provenance-migration");
        let db = root.join("runs.sqlite");

        {
            // Only the ORIGINAL base tables -- no harness/tool_allowlist/
            // trusted/response_model/scoring_id/resource_envelope/git_sha/repo
            // at all -- so reopening exercises the full additive-migration
            // mechanism, not just the two newest columns.
            let conn = Connection::open(&db).expect("open pre-migration db");
            conn.execute_batch(
                "CREATE TABLE invocations (
                    invocation_id TEXT PRIMARY KEY,
                    created_at_unix_ms INTEGER NOT NULL,
                    output_dir TEXT NOT NULL,
                    run_report_path TEXT NOT NULL,
                    report_schema_version TEXT NOT NULL,
                    report_json TEXT NOT NULL
                );
                CREATE TABLE run_records (
                    run_id TEXT PRIMARY KEY,
                    invocation_id TEXT NOT NULL REFERENCES invocations(invocation_id) ON DELETE CASCADE,
                    ordinal INTEGER NOT NULL,
                    benchmark_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    runner_kind TEXT NOT NULL,
                    config_id TEXT NOT NULL,
                    provider TEXT,
                    model TEXT,
                    created_at_unix_ms INTEGER NOT NULL,
                    output_dir TEXT NOT NULL,
                    run_report_path TEXT NOT NULL,
                    evidence_path TEXT,
                    spec_path TEXT,
                    score_metric TEXT NOT NULL,
                    successes INTEGER NOT NULL,
                    n INTEGER NOT NULL,
                    point REAL,
                    lower REAL NOT NULL,
                    upper REAL NOT NULL,
                    confidence REAL NOT NULL,
                    score_method TEXT NOT NULL,
                    eval_json TEXT NOT NULL
                );",
            )
            .expect("create pre-migration invocations/run_records tables");

            conn.execute(
                "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES ('inv-pre', 0, 'out', 'out/run-report.json', 'crucible.run_report.v1', '{}')",
                [],
            )
            .expect("seed pre-migration invocation");
            conn.execute(
                "INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json
                ) VALUES (
                    'inv-pre:pre-migration', 'inv-pre', 0, 'pre-migration-bench', 'Pre-migration',
                    'key_recall', 'probe', NULL, NULL, 0, 'out',
                    'out/run-report.json', NULL, NULL, 'pr_review_key_recall', 1,
                    1, 1.0, 0.0, 1.0, 0.95, 'Wilson', '{}'
                )",
                [],
            )
            .expect("seed pre-migration run record");
        }

        let list = list_runs(&db, RunListFilter::default())
            .expect("list runs on a ledger that predates git provenance");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].benchmark_id, "pre-migration-bench");
        assert_eq!(list.runs[0].git_sha, None);
        assert_eq!(list.runs[0].repo, None);

        let detail = show_run(&db, "inv-pre:pre-migration")
            .expect("show a pre-migration run after reopening the ledger");
        assert_eq!(detail.run.git_sha, None);
        assert_eq!(detail.run.repo, None);
        let conn = Connection::open(&db).expect("reopen migrated ledger");
        let exchange_table: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'runner_exchange_records'",
                [],
                |row| row.get(0),
            )
            .expect("query runner exchange migration");
        assert_eq!(exchange_table, 1);
    }

    fn seed_response_model_legacy_db(db: &Path, extra_column: bool) {
        let conn = Connection::open(db).expect("open legacy ledger");
        conn.execute_batch(
            "CREATE TABLE invocations (
                invocation_id TEXT PRIMARY KEY,
                created_at_unix_ms INTEGER NOT NULL,
                output_dir TEXT NOT NULL,
                run_report_path TEXT NOT NULL,
                report_schema_version TEXT NOT NULL,
                report_json TEXT NOT NULL
            );
            CREATE TABLE run_records (
                run_id TEXT PRIMARY KEY,
                invocation_id TEXT NOT NULL REFERENCES invocations(invocation_id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL,
                benchmark_id TEXT NOT NULL,
                title TEXT NOT NULL,
                runner_kind TEXT NOT NULL,
                config_id TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                created_at_unix_ms INTEGER NOT NULL,
                output_dir TEXT NOT NULL,
                run_report_path TEXT NOT NULL,
                evidence_path TEXT,
                spec_path TEXT,
                score_metric TEXT NOT NULL,
                successes INTEGER NOT NULL,
                n INTEGER NOT NULL,
                point REAL,
                lower REAL NOT NULL,
                upper REAL NOT NULL,
                confidence REAL NOT NULL,
                score_method TEXT NOT NULL,
                eval_json TEXT NOT NULL,
                harness TEXT,
                tool_allowlist TEXT,
                trace_path TEXT,
                trusted INTEGER NOT NULL DEFAULT 1,
                response_model TEXT NOT NULL DEFAULT '',
                scoring_id TEXT NOT NULL DEFAULT '',
                resource_envelope TEXT,
                git_sha TEXT,
                repo TEXT
            );
            CREATE TABLE run_record_audit (run_id TEXT NOT NULL);
            CREATE INDEX explicit_run_records_benchmark ON run_records(benchmark_id);
            CREATE TRIGGER explicit_run_records_audit
            AFTER UPDATE OF response_model ON run_records
            BEGIN
                INSERT INTO run_record_audit(run_id) VALUES (NEW.run_id);
            END;",
        )
        .expect("create legacy response-model schema");
        if extra_column {
            conn.execute("ALTER TABLE run_records ADD COLUMN legacy_extra TEXT", [])
                .expect("add unrecognized legacy column");
        }
        conn.execute(
            "INSERT INTO invocations (
                invocation_id, created_at_unix_ms, output_dir, run_report_path,
                report_schema_version, report_json
            ) VALUES ('inv-legacy', 1, 'out', 'out/report.json', 'report.v1', '{}')",
            [],
        )
        .expect("seed legacy invocation");
        conn.execute(
            "INSERT INTO run_records (
                run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric, successes,
                n, point, lower, upper, confidence, score_method, eval_json,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo
            ) VALUES
                ('run-legacy', 'inv-legacy', 0, 'legacy-bench', 'Legacy', 'key_recall',
                 'legacy-config', NULL, NULL, 1, 'out', 'out/report.json', NULL, NULL,
                 'pr_review_key_recall', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                 NULL, NULL, NULL, 1, '', '', NULL, NULL, NULL),
                ('run-legacy-preserved', 'inv-legacy', 1, 'legacy-bench', 'Legacy preserved', 'key_recall',
                 'legacy-config', NULL, NULL, 2, 'out', 'out/report.json', NULL, NULL,
                 'pr_review_key_recall', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                 NULL, NULL, NULL, 1, 'provider/model', '', NULL, NULL, NULL)",
            [],
        )
        .expect("seed legacy run rows");
    }

    #[test]
    fn response_model_migration_preserves_rows_indexes_and_triggers() {
        let root = temp_dir("response-model-preservation");
        let db = root.join("runs.sqlite");
        seed_response_model_legacy_db(&db, false);
        {
            let legacy = Connection::open(&db).expect("inspect legacy response-model schema");
            let (not_null, default_value): (i64, Option<String>) = legacy
                .query_row(
                    "SELECT \"notnull\", dflt_value FROM pragma_table_info('run_records')
                     WHERE name = 'response_model'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("read historical response-model definition");
            assert_eq!(not_null, 1);
            assert_eq!(default_value.as_deref(), Some("''"));
        }
        let conn = open_initialized(&db).expect("migrate response-model schema");
        let row_count: i64 = conn
            .query_row("SELECT count(*) FROM run_records", [], |row| row.get(0))
            .expect("count migrated run rows");
        assert_eq!(row_count, 2, "migration preserves every legacy row");
        let stored_empty: Option<String> = conn
            .query_row(
                "SELECT response_model FROM run_records WHERE run_id = 'run-legacy'",
                [],
                |row| row.get(0),
            )
            .expect("read migrated empty response model");
        assert_eq!(
            stored_empty, None,
            "legacy empty response model becomes NULL"
        );
        let stored_nonempty: Option<String> = conn
            .query_row(
                "SELECT response_model FROM run_records WHERE run_id = 'run-legacy-preserved'",
                [],
                |row| row.get(0),
            )
            .expect("read preserved response model");
        assert_eq!(stored_nonempty.as_deref(), Some("provider/model"));
        let index_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'explicit_run_records_benchmark'",
                [],
                |row| row.get(0),
            )
            .expect("query preserved index");
        assert_eq!(index_count, 1);
        let trigger_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'explicit_run_records_audit'",
                [],
                |row| row.get(0),
            )
            .expect("query preserved trigger");
        assert_eq!(trigger_count, 1);
        conn.execute(
            "UPDATE run_records SET response_model = 'provider/model' WHERE run_id = 'run-legacy'",
            [],
        )
        .expect("exercise preserved trigger");
        let audit_count: i64 = conn
            .query_row("SELECT count(*) FROM run_record_audit", [], |row| {
                row.get(0)
            })
            .expect("read trigger audit");
        assert_eq!(audit_count, 1);
    }

    #[test]
    fn harbor_reliability_migration_excludes_legacy_rows_from_denominators() {
        let root = temp_dir("harbor-reliability-migration");
        let db = root.join("runs.sqlite");
        seed_response_model_legacy_db(&db, false);
        let conn = Connection::open(&db).expect("open legacy Harbor ledger");
        conn.execute_batch(
            "CREATE TABLE harbor_task_results (
                run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
                task_id TEXT NOT NULL,
                task_digest TEXT,
                comparison_task_digest TEXT,
                passed INTEGER NOT NULL,
                reward REAL NOT NULL,
                reward_breakdown_json TEXT NOT NULL,
                agent_name TEXT NOT NULL,
                harbor_task_ref TEXT NOT NULL,
                latency_ms INTEGER,
                verifier_summary TEXT,
                artifacts_json TEXT NOT NULL,
                reliability_failure_json TEXT,
                evidence_json TEXT NOT NULL,
                PRIMARY KEY (run_id, task_id)
            );
            INSERT INTO harbor_task_results(
                run_id, task_id, passed, reward, reward_breakdown_json,
                agent_name, harbor_task_ref, artifacts_json,
                reliability_failure_json, evidence_json
            ) VALUES
                ('run-legacy', 'reliability', 0, 0.0, '{}', 'agent', 'reliability', '[]', '{\"code\":\"timeout\"}', '{}'),
                ('run-legacy', 'quality', 1, 1.0, '{}', 'agent', 'quality', '[]', NULL, '{}');",
        )
        .expect("seed legacy Harbor rows");
        drop(conn);

        let conn = open_initialized(&db).expect("migrate Harbor reliability schema");
        let migrated: (i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT quality_eligible FROM harbor_task_results WHERE task_id = 'reliability'),
                    (SELECT quality_eligible FROM harbor_task_results WHERE task_id = 'quality')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated Harbor eligibility");
        assert_eq!(migrated, (0, 1));
    }

    #[test]
    fn response_model_migration_refuses_extra_columns_without_mutation() {
        let root = temp_dir("response-model-extra-column");
        let db = root.join("runs.sqlite");
        seed_response_model_legacy_db(&db, true);
        let error = open_initialized(&db).expect_err("extra legacy column must be refused");
        assert!(
            error.to_string().contains("unrecognized column"),
            "{error:#}"
        );
        let conn = Connection::open(&db).expect("reopen refused ledger");
        let schema_meta_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta'",
                [],
                |row| row.get(0),
            )
            .expect("query refusal mutation");
        assert_eq!(
            schema_meta_count, 0,
            "refusal occurs before schema creation"
        );
        let extra_value: Option<String> = conn
            .query_row(
                "SELECT legacy_extra FROM run_records WHERE run_id = 'run-legacy'",
                [],
                |row| row.get(0),
            )
            .expect("read untouched legacy table");
        assert_eq!(extra_value, None);
        let response_not_null: i64 = conn
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('run_records') WHERE name = 'response_model'",
                [],
                |row| row.get(0),
            )
            .expect("read untouched response schema");
        assert_eq!(response_not_null, 1);
    }

    fn identity_receipt() -> CanonicalTaskReceipt {
        serde_json::from_str(r#"{
            "schema_version": "harness_census.trial_receipt.v1",
            "crucible_run_id": "identity-run",
            "cell_id": "identity-cell",
            "cell_run_id": "identity-campaign--identity-cell",
            "cell_kind": "controlled",
            "campaign_id": "identity-campaign",
            "stage_manifest_digest": "sha256:stage",
            "trial_id": "identity-trial",
            "source_cluster": "cluster",
            "task_id": "identity-task",
            "dockerfile_digest": "sha256:dockerfile",
            "gateway_digest": "sha256:gateway",
            "gateway_dockerfile_digest": "sha256:gateway-dockerfile",
            "compose_digest": "sha256:compose",
            "task_digest": "sha256:task",
            "comparison_task_digest": "sha256:comparison-task",
            "task_set_digest": "sha256:task-set",
            "task_set_size": 1,
            "retry_policy_digest": "sha256:retry",
            "agent_kwargs_base_digest": "sha256:kwargs-base",
            "profile_digest": "sha256:profile",
            "grader_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "effort_requested": "low",
            "agent_kwargs_digest": "sha256:kwargs-a",
            "agent_allowed_hosts_digest": "sha256:hosts-a",
            "harness": "omp",
            "harness_version": "17.2.11",
            "composition": "compose-a",
            "composition_digest": "sha256:composition",
            "adapter_digest": "sha256:adapter",
            "context_digest": "sha256:context",
            "context_manifest_digest": "sha256:6666666666666666666666666666666666666666666666666666666666666666",
            "context_pack_digest": "sha256:7777777777777777777777777777777777777777777777777777777777777777",
            "skill_digest": "sha256:skill",
            "mcp_digest": "sha256:mcp",
            "tool_manifest_digest": "sha256:tools",
            "network_mode": "public",
            "transport_network_mode": "allowlist",
            "network_enforcement": "docker_internal_mint_gateway",
            "task_network_enforcement": "docker_internal_network",
            "trial_status": "success",
            "transport_retry_count": 0
        }"#)
        .expect("build identity receipt")
    }

    #[test]
    fn census_cell_run_id_collision_refuses_before_child_or_aggregate_mutation() {
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runner-exchange-census");
        let root = temp_dir("census-run-id-collision");
        let db = root.join("runs.sqlite");
        let ordinary_run_id = "harness-census-v0--cell-001";
        {
            let conn = open_initialized(&db).expect("create collision ledger");
            conn.execute(
                "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES ('ordinary-invocation', 1, 'out', 'out/report.json', 'v1', '{}')",
                [],
            )
            .expect("seed ordinary invocation");
            conn.execute(
                "INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json,
                    harness, tool_allowlist, trace_path, trusted, response_model,
                    scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
                    stage_manifest_digest, task_set_digest, comparison_task_digest,
                    task_set_size, retry_policy_digest, agent_kwargs_base_digest, cell_status
                ) VALUES (
                    ?1, 'ordinary-invocation', 0, 'ordinary-benchmark', 'ordinary run',
                    'prompt_benchmark', 'ordinary-config', NULL, NULL, 1, 'out',
                    'out/report.json', NULL, NULL, 'pass', 7, 8, 0.875, 0.0, 1.0,
                    0.95, 'wilson', '{}', NULL, NULL, NULL, 1, NULL, '', NULL, NULL,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
                params![ordinary_run_id],
            )
            .expect("seed ordinary run row");
        }
        type CollisionSnapshot = (
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            Option<f64>,
        );
        let before: CollisionSnapshot = {
            let conn = Connection::open(&db).expect("open collision ledger before ingest");
            conn.query_row(
                "SELECT
                    (SELECT count(*) FROM invocations),
                    (SELECT count(*) FROM run_records),
                    (SELECT count(*) FROM runner_exchange_records),
                    (SELECT count(*) FROM harness_census_receipts),
                    (SELECT count(*) FROM harbor_task_results),
                    successes, n, point
                 FROM run_records WHERE run_id = ?1",
                params![ordinary_run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .expect("read collision ledger before ingest")
        };
        let options = crate::runner_exchange::HarborIngestOptions {
            root: source.clone(),
            ..Default::default()
        };
        let error = crate::runner_exchange::ingest_harbor_files(
            &source.join("request.json"),
            &source.join("result.json"),
            &source.join("trial.json"),
            Some(&source.join("grader.json")),
            &options,
            &db,
        )
        .expect_err("ordinary run ID collision must be refused");
        let message = format!("{error:#}");
        assert!(
            message.contains("collides with a different run identity"),
            "{message}"
        );
        let conn = Connection::open(&db).expect("open collision ledger after ingest");
        let after: CollisionSnapshot = conn
            .query_row(
                "SELECT
                    (SELECT count(*) FROM invocations),
                    (SELECT count(*) FROM run_records),
                    (SELECT count(*) FROM runner_exchange_records),
                    (SELECT count(*) FROM harness_census_receipts),
                    (SELECT count(*) FROM harbor_task_results),
                    successes, n, point
                 FROM run_records WHERE run_id = ?1",
                params![ordinary_run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .expect("read collision ledger after ingest");
        assert_eq!(after, before);
    }

    #[test]
    fn harbor_receipt_config_id_separates_every_identity_axis() {
        let receipt = identity_receipt();
        let base = harbor_receipt_config_id(&receipt);
        let (prefix, payload) = base
            .split_once(":json=")
            .expect("structured Harbor identity");
        assert_eq!(prefix, "harbor:omp");
        let identity: BTreeMap<String, String> =
            serde_json::from_str(payload).expect("Harbor identity JSON");
        assert_eq!(identity["composition"], "compose-a");
        assert_eq!(identity["task_set_size"], "1");
        assert_eq!(identity["tool_manifest_digest"], "sha256:tools");
        for (name, variant) in [
            ("Harbor version", {
                let mut value = receipt.clone();
                value.harness_version = "17.2.12".to_string();
                value
            }),
            ("composition", {
                let mut value = receipt.clone();
                value.composition = "compose-b".to_string();
                value
            }),
            ("reasoning effort", {
                let mut value = receipt.clone();
                value.effort_requested = Some("high".to_string());
                value
            }),
            ("network mode", {
                let mut value = receipt.clone();
                value.network_mode = "private".to_string();
                value
            }),
            ("transport network mode", {
                let mut value = receipt.clone();
                value.transport_network_mode = "private".to_string();
                value
            }),
            ("network enforcement", {
                let mut value = receipt.clone();
                value.network_enforcement = "broker".to_string();
                value
            }),
            ("task network enforcement", {
                let mut value = receipt.clone();
                value.task_network_enforcement = "broker".to_string();
                value
            }),
            ("base agent kwargs", {
                let mut value = receipt.clone();
                value.agent_kwargs_base_digest = "sha256:kwargs-base-b".to_string();
                value
            }),
            ("allowed hosts", {
                let mut value = receipt.clone();
                value.agent_allowed_hosts_digest = "sha256:hosts-b".to_string();
                value
            }),
            ("tool manifest digest", {
                let mut value = receipt.clone();
                value.tool_manifest_digest = Some("sha256:tools-b".to_string());
                value
            }),
        ] {
            assert_ne!(
                base,
                harbor_receipt_config_id(&variant),
                "{name} must change the persisted config identity"
            );
        }
    }

    #[test]
    fn census_migration_removes_legacy_reliability_rows_but_keeps_receipts() {
        let root = temp_dir("census-reliability-migration");
        let db = root.join("runs.sqlite");
        {
            let conn = open_initialized(&db).expect("create current ledger");
            conn.execute_batch(
                "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES
                    ('inv-quality', 1, 'out', 'out/quality.json', 'v1', '{}'),
                    ('inv-reliability', 2, 'out', 'out/reliability.json', 'v1', '{}');
                INSERT INTO runner_exchange_records (
                    invocation_id, exchange_id, task_id, repo, git_sha, adapter_name,
                    adapter_version, adapter_digest, candidate_kind, harness,
                    harness_version, composition_requested, effort_requested,
                    agent_kwargs_digest, agent_allowed_hosts_digest, model_provider,
                    model_name, status, error_code, retryable, started_at, finished_at,
                    request_json, result_json, created_at_unix_ms
                ) VALUES
                    ('inv-quality', 'exchange-quality', 'task-quality', 'repo', 'sha',
                     'adapter', '1', 'digest', 'agent', 'harbor', '1', NULL, NULL,
                     NULL, NULL, 'provider', 'model', 'success', NULL, NULL,
                     'start', 'finish', '{}', '{}', 1),
                    ('inv-reliability', 'exchange-reliability', 'task-reliability', 'repo', 'sha',
                     'adapter', '1', 'digest', 'agent', 'harbor', '1', NULL, NULL,
                     NULL, NULL, 'provider', 'model', 'refused', 'provider_error', 1,
                     'start', 'finish', '{}', '{}', 2);
                INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json,
                    harness, tool_allowlist, trace_path, trusted, response_model,
                    scoring_id, resource_envelope, git_sha, repo
                ) VALUES
                    ('quality-run', 'inv-quality', 0, 'census-bench', 'Quality', 'harbor_task',
                     'quality-config', 'provider', 'model', 1, 'out', 'out/quality.json',
                     NULL, NULL, 'hard_pass', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                     'harbor', NULL, NULL, 1, NULL, '', NULL, NULL, NULL),
                    ('reliability-run', 'inv-reliability', 0, 'census-bench', 'Reliability', 'harbor_task',
                     'reliability-config', 'provider', 'model', 2, 'out', 'out/reliability.json',
                     NULL, NULL, 'hard_pass', 0, 1, 0.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                     'harbor', NULL, NULL, 1, NULL, '', NULL, NULL, NULL);
                INSERT INTO harbor_task_results (
                    run_id, task_id, passed, reward, reward_breakdown_json, agent_name,
                    harbor_task_ref, latency_ms, verifier_summary, artifacts_json, evidence_json
                ) VALUES
                    ('quality-run', 'task-quality', 1, 1.0, '{}', 'harbor', 'task-quality',
                     NULL, NULL, '[]', '{}'),
                    ('reliability-run', 'task-reliability', 0, 0.0, '{}', 'harbor', 'task-reliability',
                     NULL, NULL, '[]', '{}');
                INSERT INTO harness_census_receipts (
                    crucible_run_id, trial_id, campaign_id, exchange_record_id,
                    request_ref, result_ref, receipt_json, created_at_unix_ms
                ) VALUES
                    ('quality-run', 'trial-quality', 'census-bench', 1, 'req-q', 'res-q',
                     '{\"trial_status\":\"quality_failure\"}', 1),
                    ('reliability-run', 'trial-reliability', 'census-bench', 2, 'req-r', 'res-r',
                     '{\"trial_status\":\"reliability_failure\"}', 2);
                PRAGMA foreign_keys = OFF;
                ALTER TABLE harness_census_receipts RENAME TO harness_census_receipts_legacy;
                CREATE TABLE harness_census_receipts (
                    crucible_run_id TEXT PRIMARY KEY REFERENCES run_records(run_id),
                    trial_id TEXT NOT NULL UNIQUE,
                    campaign_id TEXT NOT NULL,
                    exchange_record_id INTEGER NOT NULL REFERENCES runner_exchange_records(record_id),
                    request_ref TEXT NOT NULL,
                    result_ref TEXT NOT NULL,
                    receipt_json TEXT NOT NULL,
                    created_at_unix_ms INTEGER NOT NULL
                );
                INSERT INTO harness_census_receipts
                    (crucible_run_id, trial_id, campaign_id, exchange_record_id,
                     request_ref, result_ref, receipt_json, created_at_unix_ms)
                SELECT crucible_run_id, trial_id, campaign_id, exchange_record_id,
                    request_ref, result_ref, receipt_json, created_at_unix_ms
                FROM harness_census_receipts_legacy;
                DROP TABLE harness_census_receipts_legacy;",
            )
            .expect("seed legacy census receipt foreign key");
        }

        let conn = open_initialized(&db).expect("reopen and migrate census ledger");
        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM run_records),
                        (SELECT count(*) FROM harbor_task_results),
                        (SELECT count(*) FROM harness_census_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("count migrated census rows");
        assert_eq!(
            counts,
            (1, 1, 2),
            "quality rows survive and reliability rows are removed"
        );

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("census-bench"),
                ..Default::default()
            },
        )
        .expect("list migrated quality runs");
        assert_eq!(list.runs.len(), 2);
        assert!(list.runs.iter().any(|run| run.run_id == "quality-run"));
        let reliability = list
            .runs
            .iter()
            .find(|run| run.run_id == "reliability-run")
            .expect("receipt-only reliability run remains visible");
        assert_eq!(reliability.cell_status.as_deref(), Some("invalid"));
        assert_eq!(reliability.n, 0);

        let history = score_history(&db, "census-bench", "reliability-config")
            .expect("query reliability history");
        assert!(
            history.points.is_empty(),
            "reliability rows are absent from history"
        );
        assert_eq!(
            score_history(&db, "census-bench", "quality-config")
                .expect("query quality history")
                .points
                .len(),
            1
        );
        assert!(
            compare_configs(
                &db,
                "census-bench",
                "reliability-config",
                "quality-config",
                0.05,
                false,
            )
            .is_err(),
            "compare excludes the removed reliability score"
        );

        let detail = show_run(&db, "reliability-run").expect("show receipt-only reliability run");
        assert_eq!(detail.run.score_metric, "reliability_failure");
        assert!(detail.run_record.is_none());
        assert_eq!(detail.census_receipts.len(), 1);
        assert!(detail.harbor_tasks.is_empty());
    }

    #[test]
    fn opening_a_ledger_adds_prompt_quality_columns_with_historical_true_default() {
        let root = temp_dir("prompt-quality-migration");
        let db = root.join("runs.sqlite");
        {
            let conn = Connection::open(&db).expect("open pre-migration ledger");
            conn.execute_batch(
                "CREATE TABLE prompt_task_results (
                    run_id TEXT NOT NULL,
                    task_id TEXT NOT NULL,
                    passed INTEGER NOT NULL,
                    latency_ms INTEGER,
                    response_id TEXT,
                    requested_model TEXT,
                    response_model TEXT,
                    prompt_hash TEXT,
                    rubric_hash TEXT,
                    tracked_results_json TEXT NOT NULL DEFAULT '[]',
                    prompt_tokens INTEGER,
                    completion_tokens INTEGER,
                    total_tokens INTEGER,
                    cost_usd REAL,
                    output_text TEXT,
                    evidence_json TEXT NOT NULL,
                    PRIMARY KEY (run_id, task_id)
                );",
            )
            .expect("create pre-metric prompt task table");
            conn.execute(
                "INSERT INTO prompt_task_results (run_id, task_id, passed, evidence_json)
                 VALUES ('legacy-run', 'legacy-task', 1, '{}')",
                [],
            )
            .expect("insert pre-migration prompt task");
        }

        let conn = open_initialized(&db).expect("migrate ledger");
        let mut stmt = conn
            .prepare("PRAGMA table_info(prompt_task_results)")
            .expect("prepare schema query");
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(1))
            .expect("query columns")
            .collect::<std::result::Result<_, _>>()
            .expect("read columns");
        assert!(columns.iter().any(|column| column == "pass_metric"));
        assert!(columns.iter().any(|column| column == "pass_k"));
        assert!(columns.iter().any(|column| column == "quality_eligible"));
        let quality_eligible: i64 = conn
            .query_row(
                "SELECT quality_eligible FROM prompt_task_results
                 WHERE run_id = 'legacy-run' AND task_id = 'legacy-task'",
                [],
                |row| row.get(0),
            )
            .expect("read migrated prompt eligibility");
        assert_eq!(quality_eligible, 1);
    }
    #[test]
    fn reopening_ledger_backfills_legacy_agentic_unknown_prompt_rows() {
        let root = temp_dir("prompt-unknown-migration");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report(&root, "test/judge-model", true);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read agentic evidence"),
        )
        .expect("agentic evidence is JSON");
        evidence["tasks"][0]["verdict"] = serde_json::json!("unknown");
        evidence["tasks"][0]["passed"] = serde_json::json!(false);
        std::fs::write(evidence_path, serde_json::to_string(&evidence).unwrap())
            .expect("rewrite agentic UNKNOWN evidence");
        persist_report(&db, &report).expect("persist agentic UNKNOWN report");

        let legacy = Connection::open(&db).expect("open persisted ledger");
        legacy
            .execute("UPDATE prompt_task_results SET quality_eligible = 1", [])
            .expect("simulate legacy default eligibility");
        drop(legacy);

        let conn = open_initialized(&db).expect("reopen migrated ledger");
        let quality_eligible: i64 = conn
            .query_row(
                "SELECT quality_eligible FROM prompt_task_results",
                [],
                |row| row.get(0),
            )
            .expect("read migrated UNKNOWN eligibility");
        assert_eq!(quality_eligible, 0);
    }

    // ---- resolve_power / PowerResolution -------------------------------
    //
    // Kotawala's resolution diagnostic (arXiv:2605.30315) beside a paired
    // McNemar comparison. Reference (b, c, n) cases below are pinned against
    // hand-verified McNemar p-values and `required_n_paired` outputs (see
    // `crucible-core/src/measure/power.rs` for the underlying formula's own
    // pinned tests) — this module only checks that `resolve_power` wires
    // them together correctly and produces the right `diagnosis` label.

    fn mcnemar_outcome(b: u64, c: u64, alpha: f64) -> McnemarOutcome {
        let cmp = PairedComparison::mcnemar(b, c);
        McnemarOutcome {
            b: cmp.b,
            c: cmp.c,
            statistic: cmp.statistic,
            p_value: cmp.p_value,
            verdict: cmp.verdict(alpha),
        }
    }

    #[test]
    fn resolve_power_reports_signal_diagnosis_regardless_of_resolution_ratio() {
        // b=1, c=9 (n=10): exact binomial p ~= 0.0215 < 0.05 -> Signal.
        let outcome = mcnemar_outcome(1, 9, 0.05);
        assert_eq!(outcome.verdict, DeltaVerdict::Signal);
        let resolution = resolve_power(&outcome, 10, 0.05);
        assert_eq!(resolution.diagnosis, "signal");
    }

    #[test]
    fn resolve_power_distinguishes_no_effect_from_underpowered_at_the_same_alpha() {
        // Two InsideNoiseFloor comparisons at the same alpha, but one was
        // adequately powered for the effect it showed (q >= 1: "no_effect")
        // and the other was not (q < 1: "underpowered") — the exact
        // distinction acceptance criterion 4 requires.

        // b=0, c=5, n=10: chi2-path p ~= 0.0625 > 0.05 -> InsideNoiseFloor,
        // but required_n_paired(0, 5, 10) == 8 <= 10, so q = 10/8 = 1.25.
        let adequately_powered = mcnemar_outcome(0, 5, 0.05);
        assert_eq!(adequately_powered.verdict, DeltaVerdict::InsideNoiseFloor);
        let resolution = resolve_power(&adequately_powered, 10, 0.05);
        assert_eq!(resolution.required_n, Some(8));
        let q = resolution
            .resolution_ratio
            .expect("resolution ratio is defined");
        assert!(q >= 1.0, "q = {q}");
        assert_eq!(resolution.diagnosis, "no_effect");

        // b=3, c=7, n=10: p ~= 0.34 > 0.05 -> InsideNoiseFloor, but
        // required_n_paired(3, 7, 10) == 42 > 10, so q = 10/42 ~= 0.24.
        let underpowered = mcnemar_outcome(3, 7, 0.05);
        assert_eq!(underpowered.verdict, DeltaVerdict::InsideNoiseFloor);
        let resolution = resolve_power(&underpowered, 10, 0.05);
        assert_eq!(resolution.required_n, Some(42));
        let q = resolution
            .resolution_ratio
            .expect("resolution ratio is defined");
        assert!(q < 1.0, "q = {q}");
        assert_eq!(resolution.diagnosis, "underpowered");
    }

    #[test]
    fn resolve_power_reports_no_discordance_when_every_pair_concords() {
        let outcome = mcnemar_outcome(0, 0, 0.05);
        assert_eq!(outcome.verdict, DeltaVerdict::InsideNoiseFloor);
        let resolution = resolve_power(&outcome, 20, 0.05);
        assert_eq!(resolution.resolution_ratio, None);
        assert_eq!(resolution.required_n, None);
        assert_eq!(resolution.minimum_detectable_effect, None);
        assert_eq!(resolution.diagnosis, "no_discordance");
    }

    #[test]
    fn resolve_power_reports_no_effect_for_a_balanced_tie() {
        // b = c = 5: a real, measured, perfectly balanced discordance —
        // McNemar's own strongest "no evidence of a difference" case, not a
        // sign of too little data (MDE is still well-defined here).
        let outcome = mcnemar_outcome(5, 5, 0.05);
        assert_eq!(outcome.verdict, DeltaVerdict::InsideNoiseFloor);
        let resolution = resolve_power(&outcome, 20, 0.05);
        assert_eq!(resolution.resolution_ratio, None);
        assert_eq!(resolution.required_n, None);
        assert!(resolution.minimum_detectable_effect.is_some());
        assert_eq!(resolution.diagnosis, "no_effect");
    }

    #[test]
    fn resolve_power_uses_the_fixed_target_power_and_the_caller_alpha() {
        let outcome = mcnemar_outcome(1, 9, 0.01);
        let resolution = resolve_power(&outcome, 10, 0.01);
        assert_eq!(resolution.alpha, 0.01);
        assert_eq!(resolution.power, RESOLUTION_TARGET_POWER);
    }

    fn write_prompt_spec(path: &Path, system_prompt: &str) {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": "crucible.eval_spec.v1",
                "id": "prompt-smoke-v0",
                "task": "prompt smoke",
                "inputs": "one prompt",
                "outputs": "text",
                "graders": {"graders": [{"id": "text", "kind": "deterministic"}]},
                "aggregation": "proportion",
                "uncertainty": {"method": "wilson", "confidence": 0.95},
                "decision": "test prompt execution",
                "runner": {
                    "kind": "prompt_benchmark",
                    "corpus": {
                        "source": "prompt_benchmark",
                        "config": {
                            "provider": "open_router",
                            "model": "treated",
                            "system_prompt": system_prompt,
                            "credential_env": "OPENROUTER_API_KEY"
                        },
                        "tasks": [{
                            "task_id": "exact",
                            "prompt": "reply crucible-smoke",
                            "expectation": {"kind": "exact", "value": "crucible-smoke"}
                        }]
                    }
                }
            }))
            .expect("serialize prompt spec"),
        )
        .expect("write spec artifact");
    }

    fn prompt_report(root: &Path, model: &str, success: bool) -> RunReport {
        prompt_report_with_temperature(root, model, success, Some(0))
    }

    fn prompt_report_with_temperature(
        root: &Path,
        model: &str,
        success: bool,
        temperature: Option<u32>,
    ) -> RunReport {
        let out = root.join(model.replace('/', "-"));
        std::fs::create_dir_all(&out).expect("create output dir");
        write_prompt_spec(&root.join("prompt-smoke-v0.json"), "prompt-one");
        let mut prompt_evidence = serde_json::json!({
            "schema_version": "crucible.prompt_run_evidence.v1",
            "spec_id": "prompt-smoke-v0",
            "spec": root.join("prompt-smoke-v0.json").display().to_string(),
            "runner": "prompt_benchmark",
            "provider": "open_router",
            "model": model,
            "system_prompt_hash": "fnv1a64:test",
            "max_output_units": 8,
            "score": {
                "metric": "prompt_rubric_pass_rate",
                "successes": if success { 1 } else { 0 },
                "n": 1,
                "point": if success { 1.0 } else { 0.0 },
                "lower": 0.0,
                "upper": 1.0,
                "confidence": 0.95,
                "method": "Wilson"
            },
            "totals": {
                "tasks": 1,
                "passed": if success { 1 } else { 0 },
                "failed": if success { 0 } else { 1 }
            },
            "tasks": [{
                "task_id": "exact",
                "class": "format_adherence",
                "prompt_hash": "fnv1a64:prompt",
                "rubric_hash": "fnv1a64:rubric",
                "passed": success,
                "output": if success { "crucible-smoke" } else { "miss" },
                "latency_ms": 42,
                "response_id": "fake-response",
                "requested_model": model,
                "response_model": model,
                "prompt_tokens": 7,
                "completion_tokens": 3,
                "total_tokens": 10,
                "cost_usd": 0.0
            }]
        });
        if let Some(temperature) = temperature {
            prompt_evidence["temperature"] = serde_json::json!(temperature);
        }
        let evidence_path = out.join("prompt-run.json");
        std::fs::write(
            &evidence_path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&prompt_evidence).unwrap()
            ),
        )
        .expect("write prompt evidence");

        RunReport {
            schema_version: RUN_REPORT_SCHEMA,
            output_dir: out.display().to_string(),
            evals: vec![EvalReport {
                id: "prompt-smoke-v0".to_string(),
                title: "Prompt smoke".to_string(),
                score: Score {
                    metric: "prompt_rubric_pass_rate",
                    successes: if success { 1 } else { 0 },
                    n: 1,
                    point: Some(if success { 1.0 } else { 0.0 }),
                    lower: 0.0,
                    upper: 1.0,
                    confidence: 0.95,
                    method: "Wilson",
                },
                pass_at_k: None,
                artifacts: vec![
                    root.join("prompt-smoke-v0.json").display().to_string(),
                    evidence_path.display().to_string(),
                ],
                notes: Vec::new(),
            }],
        }
    }

    fn pass_k_report(
        root: &Path,
        candidate_id: &str,
        arena_version: &str,
        composition_hash: &str,
        k: u64,
        passed: bool,
    ) -> RunReport {
        let out = root.join(format!("pass-k-{}-{k}", candidate_id.replace('/', "-")));
        std::fs::create_dir_all(&out).expect("create pass^k output dir");
        let spec_path = root.join("key-recall-v0.json");
        std::fs::write(
            &spec_path,
            r#"{"schema_version":"crucible.eval_spec.v1","task":"key-recall"}"#,
        )
        .expect("write pass^k spec artifact");
        let tasks: Vec<Value> = (0..k)
            .map(|trial| {
                serde_json::json!({
                    "task_id": "shared-task",
                    "run_id": format!("{candidate_id}-{trial}"),
                    "trial": trial,
                    "candidate_id": candidate_id,
                    "candidate_kind": "mutable-label",
                    "arena_id": "review-arena",
                    "arena_version": arena_version,
                    "composition_hash": composition_hash,
                    "missed": if passed { 0 } else { 1 },
                    "false_positives": 0,
                    "dropped_invalid": 0,
                    "error": null,
                    "scorer_error": null
                })
            })
            .collect();
        let evidence = serde_json::json!({
            "schema_version": "crucible.spec_run_evidence.v1",
            "spec_id": "key-recall-v0",
            "spec": spec_path.display().to_string(),
            "runner": "key_recall",
            "corpus": {
                "source": "daedalus_trials",
                "arena_id": "review-arena",
                "arena_version": arena_version,
                "composition_hash": composition_hash,
                "candidate_id": candidate_id
            },
            "score": {
                "metric": "pr_review_key_recall",
                "successes": if passed { 1 } else { 0 },
                "n": 1,
                "point": if passed { 1.0 } else { 0.0 },
                "lower": 0.0,
                "upper": 1.0,
                "confidence": 0.95,
                "method": "Wilson"
            },
            "tasks": tasks,
            "pass_k": {
                "k": k,
                "score": {
                    "metric": "pass_k_task_consistency",
                    "successes": if passed { 1 } else { 0 },
                    "n": 1,
                    "point": if passed { 1.0 } else { 0.0 },
                    "lower": 0.0,
                    "upper": 1.0,
                    "confidence": 0.95,
                    "method": "Wilson"
                }
            }
        });
        let evidence_path = out.join("task-results.json");
        std::fs::write(
            &evidence_path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("write pass^k evidence");

        RunReport {
            schema_version: RUN_REPORT_SCHEMA,
            output_dir: out.display().to_string(),
            evals: vec![EvalReport {
                id: "key-recall-v0".to_string(),
                title: "Key recall".to_string(),
                score: Score {
                    metric: "pr_review_key_recall",
                    successes: if passed { 1 } else { 0 },
                    n: 1,
                    point: Some(if passed { 1.0 } else { 0.0 }),
                    lower: 0.0,
                    upper: 1.0,
                    confidence: 0.95,
                    method: "Wilson",
                },
                pass_at_k: None,
                artifacts: vec![
                    spec_path.display().to_string(),
                    evidence_path.display().to_string(),
                ],
                notes: Vec::new(),
            }],
        }
    }

    fn set_system_prompt_hash(report: &RunReport, hash: &str) {
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
        )
        .expect("parse prompt evidence");
        evidence["system_prompt_hash"] = serde_json::json!(hash);
        std::fs::write(
            evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite prompt evidence");
    }

    fn add_tracked_result(report: &RunReport, check_id: &str, passed: bool) {
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
        )
        .expect("prompt evidence is JSON");
        evidence["tasks"][0]["tracked_results"] =
            serde_json::json!([{ "id": check_id, "passed": passed }]);
        std::fs::write(
            evidence_path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("rewrite prompt evidence with tracked results");
    }

    /// Fabricated `crucible.harbor_run_evidence.v1` evidence — no real
    /// `harbor`/Docker subprocess involved, matching this file's existing
    /// prompt/judge fixture style (persistence and pairing are tested against
    /// the evidence shape, not against a live Harbor run; that's covered by
    /// the crucible-034 receipt's separate live smoke transcript).
    fn harbor_report(root: &Path, agent: &str, task_id: &str, passed: bool) -> RunReport {
        let out = root.join(format!("harbor-{agent}-{task_id}"));
        std::fs::create_dir_all(&out).expect("create output dir");
        std::fs::write(
            root.join("harbor-smoke-v0.json"),
            r#"{"schema_version":"crucible.eval_spec.v1","task":"harbor-smoke"}"#,
        )
        .expect("write spec artifact");
        let reward = if passed { 1.0 } else { 0.0 };
        let harbor_evidence = serde_json::json!({
            "schema_version": "crucible.harbor_run_evidence.v1",
            "spec_id": "harbor-smoke-v0",
            "spec": root.join("harbor-smoke-v0.json").display().to_string(),
            "runner": "harbor_task",
            "agent": agent,
            "score": {
                "metric": "harbor_reward_pass_rate",
                "successes": if passed { 1 } else { 0 },
                "n": 1,
                "point": if passed { 1.0 } else { 0.0 },
                "lower": 0.0,
                "upper": 1.0,
                "confidence": 0.95,
                "method": "Wilson"
            },
            "totals": {
                "tasks": 1,
                "passed": if passed { 1 } else { 0 },
                "failed": if passed { 0 } else { 1 }
            },
            "tasks": [{
                "task_id": task_id,
                "task_dir": "/tmp/does-not-matter",
                "agent": agent,
                "harbor_task_ref": format!("misty-step/{task_id}"),
                "passed": passed,
                "reward": reward,
                "reward_breakdown": {"reward": reward},
                "latency_ms": 13000,
                "verifier_summary": if passed { "1" } else { "0" },
                "evidence_json": {"task_name": format!("misty-step/{task_id}")}
            }]
        });
        let evidence_path = out.join("harbor-run.json");
        std::fs::write(
            &evidence_path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&harbor_evidence).unwrap()
            ),
        )
        .expect("write harbor evidence");

        RunReport {
            schema_version: RUN_REPORT_SCHEMA,
            output_dir: out.display().to_string(),
            evals: vec![EvalReport {
                id: "harbor-smoke-v0".to_string(),
                title: "Harbor smoke".to_string(),
                score: Score {
                    metric: "harbor_reward_pass_rate",
                    successes: if passed { 1 } else { 0 },
                    n: 1,
                    point: Some(if passed { 1.0 } else { 0.0 }),
                    lower: 0.0,
                    upper: 1.0,
                    confidence: 0.95,
                    method: "Wilson",
                },
                pass_at_k: None,
                artifacts: vec![
                    root.join("harbor-smoke-v0.json").display().to_string(),
                    evidence_path.display().to_string(),
                ],
                notes: Vec::new(),
            }],
        }
    }

    fn add_harbor_reliability_task(report: &RunReport, task_id: &str) {
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(evidence_path).unwrap()).unwrap();
        let agent = evidence["agent"].clone();
        evidence["reliability_failures"] = serde_json::json!(1);
        evidence["tasks"]
            .as_array_mut()
            .expect("Harbor tasks")
            .push(serde_json::json!({
                "task_id": task_id,
                "task_dir": "/tmp/does-not-matter",
                "agent": agent,
                "harbor_task_ref": format!("misty-step/{task_id}"),
                "passed": null,
                "reward": null,
                "reward_breakdown": null,
                "reliability_failure": {
                    "code": "provider_rate_limited",
                    "retryable": true
                },
                "latency_ms": 1000,
                "evidence_json": {"exception_info": {"exception_type": "RateLimitError"}}
            }));
        std::fs::write(evidence_path, serde_json::to_vec_pretty(&evidence).unwrap())
            .expect("write Harbor reliability fixture");
    }

    /// Rewrite a persisted-and-reloadable harbor evidence fixture's
    /// `resource_envelope` -- `None` explicitly clears any key rather than
    /// leaving it absent (harbor_report never writes one), so callers can
    /// build both "declared" and "declared absent" fixtures from one helper.
    fn harbor_report_with_envelope(
        root: &Path,
        agent: &str,
        task_id: &str,
        passed: bool,
        envelope: Option<serde_json::Value>,
    ) -> RunReport {
        let report = harbor_report(root, agent, task_id, passed);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
        match envelope {
            Some(envelope) => evidence["resource_envelope"] = envelope,
            None => {
                if let Some(obj) = evidence.as_object_mut() {
                    obj.remove("resource_envelope");
                }
            }
        }
        std::fs::write(
            &evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite harbor evidence with a resource_envelope override");
        report
    }

    fn agentic_judge_report(root: &Path, model: &str, verdict: bool) -> RunReport {
        let out = root.join(format!("judge-{}", model.replace('/', "-")));
        std::fs::create_dir_all(&out).expect("create output dir");
        std::fs::write(
            root.join("agentic-judge-smoke.json"),
            r#"{"schema_version":"crucible.eval_spec.v1","task":"agentic-judge-smoke"}"#,
        )
        .expect("write spec artifact");
        let judge_evidence = serde_json::json!({
            "schema_version": "crucible.agentic_judge_evidence.v1",
            "spec_id": "agentic-judge-smoke",
            "spec": root.join("agentic-judge-smoke.json").display().to_string(),
            "runner": "agentic_judge",
            "provider": "open_router",
            "model": model,
            "temperature": 0,
            "system_prompt_hash": "fnv1a64:judge-protocol",
            "score": {
                "metric": "judge_pass_rate",
                "successes": if verdict { 1 } else { 0 },
                "n": 1,
                "point": if verdict { 1.0 } else { 0.0 },
                "lower": 0.0,
                "upper": 1.0,
                "confidence": 0.95,
                "method": "Wilson"
            },
            "totals": {
                "tasks": 1,
                "passed": if verdict { 1 } else { 0 },
                "failed": if verdict { 0 } else { 1 }
            },
            "tasks": [{
                "task_id": "real-1",
                "prompt_hash": "fnv1a64:judge-prompt",
                "rubric_hash": "fnv1a64:judge-rubric",
                "expected_pass": serde_json::Value::Null,
                "passed": verdict,
                "output": if verdict { "VERDICT: PASS\ngood" } else { "VERDICT: FAIL\nbad" },
                "latency_ms": 42,
                "response_id": "fake-judge-response",
                "requested_model": model,
                "response_model": model,
                "prompt_tokens": 7,
                "completion_tokens": 3,
                "total_tokens": 10,
                "cost_usd": 0.0
            }]
        });
        let evidence_path = out.join("agentic-judge-run.json");
        std::fs::write(
            &evidence_path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&judge_evidence).unwrap()
            ),
        )
        .expect("write agentic judge evidence");

        // The trace artifact `run_agentic_judge_with_client` writes alongside
        // its evidence (backlog 030) — enough here to prove the run-store
        // recognizes and points to it, not a full step-by-step fixture.
        let trace = serde_json::json!({
            "schema_version": "crucible.trace.v1",
            "subject_id": "agentic-judge-smoke",
            "steps": [{
                "sequence": 0,
                "kind": "judge_call",
                "label": "real-1",
                "detail": {"model": model},
            }, {
                "sequence": 1,
                "kind": "verdict_parsed",
                "label": "real-1",
                "detail": {"raw_output": if verdict { "VERDICT: PASS\ngood" } else { "VERDICT: FAIL\nbad" }},
                "outcome": if verdict { "pass" } else { "fail" },
            }],
        });
        let trace_path = out.join("agentic-judge-trace.json");
        std::fs::write(
            &trace_path,
            format!("{}\n", serde_json::to_string_pretty(&trace).unwrap()),
        )
        .expect("write agentic judge trace");

        RunReport {
            schema_version: RUN_REPORT_SCHEMA,
            output_dir: out.display().to_string(),
            evals: vec![EvalReport {
                id: "agentic-judge-smoke".to_string(),
                title: "Agentic judge smoke".to_string(),
                score: Score {
                    metric: "judge_pass_rate",
                    successes: if verdict { 1 } else { 0 },
                    n: 1,
                    point: Some(if verdict { 1.0 } else { 0.0 }),
                    lower: 0.0,
                    upper: 1.0,
                    confidence: 0.95,
                    method: "Wilson",
                },
                pass_at_k: None,
                artifacts: vec![
                    root.join("agentic-judge-smoke.json").display().to_string(),
                    evidence_path.display().to_string(),
                    trace_path.display().to_string(),
                ],
                notes: Vec::new(),
            }],
        }
    }

    /// Like [`agentic_judge_report`] but with a `calibration` object attached
    /// to the judge evidence — the shape `run_agentic_judge_with_client`
    /// writes when the run declared calibration tasks (backlog 029).
    fn agentic_judge_report_with_calibration(
        root: &Path,
        model: &str,
        licence_key: &str,
        unlocked: bool,
    ) -> RunReport {
        let report = agentic_judge_report(root, model, true);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
        evidence["calibration"] = serde_json::json!({
            "schema_version": "crucible.calibration_record.v1",
            "judge_id": model,
            "n": 5,
            "agreement": if unlocked { 0.9 } else { 0.4 },
            "cohen_kappa": if unlocked { 0.8 } else { 0.1 },
            "confusion": {
                "true_positive": 4, "false_positive": 1, "false_negative": 0, "true_negative": 0
            },
            "false_positive_rate": 1.0,
            "false_negative_rate": 0.0,
            "unknown_count": 0,
            "generator_id": "test/generator",
            "self_evaluation_bias_risk": false,
            "unlock_threshold": 0.8,
            "unlocked": unlocked,
            "licence_key": licence_key,
        });
        std::fs::write(
            &evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite judge evidence with calibration");
        report
    }

    #[test]
    fn judge_calibration_licence_is_queryable_across_runs() {
        let root = temp_dir("judge-licence");
        let db = root.join("runs.sqlite");
        let licence_key = "judge-licence:v1:test/judge-model:hash-a:hash-b";

        assert!(
            judge_licence_status(&db, licence_key)
                .expect("query before any run")
                .is_none(),
            "no run has measured this identity yet — reads as locked/unlicensed"
        );

        let report =
            agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, true);
        persist_report(&db, &report).expect("persist judge report with calibration");

        let status = judge_licence_status(&db, licence_key)
            .expect("query after a run")
            .expect("a licence now exists for this key");
        assert_eq!(status.judge_model, "test/judge-model");
        assert!(status.unlocked);
        assert_eq!(status.n, 5);
        assert!((status.agreement - 0.9).abs() < 1e-9);
        assert_eq!(status.generator_id.as_deref(), Some("test/generator"));
        assert_eq!(status.calibration_json["licence_key"], licence_key);
    }

    #[test]
    fn judge_calibration_licence_is_invalidated_by_a_different_key() {
        // Same judge model, but a different prompt/rubric identity (a
        // different licence key) — querying the OLD key after a run measured
        // under a NEW key must not resurrect a stale unlock: the two keys are
        // simply unrelated rows.
        let root = temp_dir("judge-licence-invalidate");
        let db = root.join("runs.sqlite");
        let old_key = "judge-licence:v1:test/judge-model:old-prompt-hash:old-rubric-hash";
        let new_key = "judge-licence:v1:test/judge-model:new-prompt-hash:new-rubric-hash";

        let old_report =
            agentic_judge_report_with_calibration(&root, "test/judge-model", old_key, true);
        persist_report(&db, &old_report).expect("persist run under the old key");
        assert!(
            judge_licence_status(&db, old_key)
                .expect("query old key")
                .expect("old key is licensed")
                .unlocked
        );

        // A prompt/rubric change yields a new key; that new identity starts
        // unmeasured even though the same judge model already has a licence
        // under the old key.
        assert!(
            judge_licence_status(&db, new_key)
                .expect("query new key")
                .is_none(),
            "a changed prompt/rubric must not inherit the old key's unlock state"
        );
    }

    #[test]
    fn judge_calibration_licence_reflects_the_latest_measurement_under_the_same_key() {
        let root = temp_dir("judge-licence-update");
        let db = root.join("runs.sqlite");
        let licence_key = "judge-licence:v1:test/judge-model:hash-a:hash-b";

        let locked_report =
            agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, false);
        persist_report(&db, &locked_report).expect("persist the locked run");
        assert!(
            !judge_licence_status(&db, licence_key)
                .unwrap()
                .unwrap()
                .unlocked
        );

        let unlocked_report =
            agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, true);
        persist_report(&db, &unlocked_report).expect("persist the unlocked run");
        assert!(
            judge_licence_status(&db, licence_key)
                .unwrap()
                .unwrap()
                .unlocked,
            "a later run under the same licence key updates the standing licence"
        );
    }

    #[test]
    fn persists_agentic_judge_provenance_under_a_distinct_config_namespace() {
        let root = temp_dir("judge-persist");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report(&root, "test/judge-model", true);
        persist_report(&db, &report).expect("persist judge report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("agentic-judge-smoke"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].runner_kind, "agentic_judge");
        assert_eq!(list.runs[0].model.as_deref(), Some("test/judge-model"));
        assert!(
            list.runs[0].config_id.starts_with("judge:"),
            "judge runs get a distinct config namespace from prompt runs: {}",
            list.runs[0].config_id
        );

        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        assert_eq!(detail.prompt_tasks.len(), 1);
        assert_eq!(detail.prompt_tasks[0].task_id, "real-1");
        let card = detail
            .evaluation_card
            .as_ref()
            .expect("evaluation card is persisted");
        assert_eq!(
            card["provenance"]["model"], "test/judge-model",
            "the judge model is recorded as run provenance"
        );
        assert_eq!(card["provenance"]["prompt_hash"], "fnv1a64:judge-prompt");
        assert_eq!(card["provenance"]["rubric_hash"], "fnv1a64:judge-rubric");
    }

    // ---- backlog 971: the calibration gate is structural -----------------

    #[test]
    fn a_locked_judge_run_persists_as_untrusted() {
        let root = temp_dir("judge-untrusted");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report_with_calibration(
            &root,
            "test/judge-model",
            "judge-licence:v2:test/judge-model:hash-a:hash-b:agentic-judge-smoke",
            false,
        );
        persist_report(&db, &report).expect("persist locked judge report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("agentic-judge-smoke"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert!(
            !list.runs[0].trusted,
            "a run whose calibration did not unlock must persist as untrusted"
        );
        let normalized = ledger::list_attempts(
            &db,
            &ledger::AttemptListFilter {
                benchmark_id: Some("agentic-judge-smoke".to_string()),
                ..Default::default()
            },
        )
        .expect("query normalized locked judge attempt");
        assert_eq!(normalized.attempts.len(), 1);
        assert_eq!(normalized.attempts[0].outcome, "pass");
        assert!(!normalized.attempts[0].quality_eligible);
        assert_eq!(normalized.attempts[0].score, Some(1.0));
        let detail = ledger::show_attempt(&db, &normalized.attempts[0].attempt_id)
            .expect("show normalized locked judge attempt");
        assert_eq!(detail.record["terminal"]["score"]["point"], 1.0);
    }
    #[test]
    fn zero_sample_normalized_outcome_erases_score_fields() {
        let root = temp_dir("normalized-zero-sample");
        let db = root.join("runs.sqlite");
        let mut report = agentic_judge_report(&root, "test/judge-model", true);
        report.evals[0].score.successes = 0;
        report.evals[0].score.n = 0;
        report.evals[0].score.point = None;
        report.evals[0].score.lower = 0.0;
        report.evals[0].score.upper = 0.0;
        persist_report(&db, &report).expect("persist zero-sample report");

        let normalized = ledger::list_attempts(
            &db,
            &ledger::AttemptListFilter {
                benchmark_id: Some("agentic-judge-smoke".to_string()),
                ..Default::default()
            },
        )
        .expect("query zero-sample normalized attempt");
        assert_eq!(normalized.attempts.len(), 1);
        assert_eq!(normalized.attempts[0].outcome, "unknown");
        assert!(!normalized.attempts[0].quality_eligible);
        assert_eq!(normalized.attempts[0].score, None);
        let detail = ledger::show_attempt(&db, &normalized.attempts[0].attempt_id)
            .expect("show zero-sample normalized attempt");
        assert_eq!(detail.record["terminal"]["score"], serde_json::json!({}));
    }

    #[test]
    fn an_unlocked_judge_run_persists_as_trusted() {
        let root = temp_dir("judge-trusted");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report_with_calibration(
            &root,
            "test/judge-model",
            "judge-licence:v2:test/judge-model:hash-a:hash-b:agentic-judge-smoke",
            true,
        );
        persist_report(&db, &report).expect("persist unlocked judge report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("agentic-judge-smoke"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert!(
            list.runs[0].trusted,
            "a run whose calibration unlocked must persist as trusted"
        );
        let normalized = ledger::list_attempts(
            &db,
            &ledger::AttemptListFilter {
                judge_calibration_status: Some("unlocked".to_string()),
                ..Default::default()
            },
        )
        .expect("query normalized calibration status");
        assert_eq!(normalized.attempts.len(), 1);
        assert_eq!(
            normalized.attempts[0].judge_calibration_status.as_deref(),
            Some("unlocked")
        );
    }

    #[test]
    fn a_judge_run_with_no_calibration_measured_persists_as_untrusted() {
        // `agentic_judge_report` (unlike `agentic_judge_report_with_calibration`)
        // writes no "calibration" key at all — an unmeasured judge, which must
        // read as untrusted (diagnostic, not licensed), not silently trusted.
        let root = temp_dir("judge-unmeasured");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report(&root, "test/judge-model", true);
        persist_report(&db, &report).expect("persist unmeasured judge report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("agentic-judge-smoke"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert!(
            !list.runs[0].trusted,
            "a judge run that never declared calibration tasks has no measured licence \
             and must persist as untrusted, not silently trusted"
        );
        let normalized = ledger::list_attempts(
            &db,
            &ledger::AttemptListFilter {
                judge_calibration_status: Some("missing".to_string()),
                ..Default::default()
            },
        )
        .expect("query missing calibration status");
        assert_eq!(normalized.attempts.len(), 1);
    }

    #[test]
    fn a_non_judge_run_always_persists_as_trusted() {
        // The calibration gate does not apply to prompt_benchmark/key_recall/
        // harbor_task — they carry no CalibrationRecord concept at all.
        let root = temp_dir("non-judge-trusted");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", true))
            .expect("persist prompt report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert!(
            list.runs[0].trusted,
            "a non-judge runner kind is always trusted; the gate is judge-specific"
        );
    }

    #[test]
    fn compare_configs_refuses_a_comparison_involving_an_untrusted_run() {
        let root = temp_dir("compare-untrusted");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &agentic_judge_report_with_calibration(
                &root,
                "test/judge-a",
                "judge-licence:v2:test/judge-a:hash-a:hash-b:agentic-judge-smoke",
                false, // locked
            ),
        )
        .expect("persist locked judge run");
        persist_report(
            &db,
            &agentic_judge_report_with_calibration(
                &root,
                "test/judge-b",
                "judge-licence:v2:test/judge-b:hash-a:hash-b:agentic-judge-smoke",
                true, // unlocked
            ),
        )
        .expect("persist unlocked judge run");

        let comparison = compare_configs(
            &db,
            "agentic-judge-smoke",
            "test/judge-a",
            "test/judge-b",
            0.05,
            false,
        )
        .expect("compare configs");

        assert_eq!(comparison.comparison_kind, "untrusted_run_refused");
        assert!(
            comparison.paired.is_none(),
            "a refused comparison must not carry a paired verdict a findings \
             journal could read as a signal"
        );
        assert!(comparison.resolution.is_none());
        assert_eq!(comparison.common_tasks, 0);
        assert!(!comparison.left.trusted);
        assert!(comparison.right.trusted);
    }

    // ---- backlog 973: config-identity completeness -----------------------

    /// Rewrite every task's `response_model` in a persisted-and-reloadable
    /// evidence fixture to `response_model` — the same "load, mutate, rewrite"
    /// shape `agentic_judge_report_with_calibration` already uses.
    fn prompt_report_with_response_model(
        root: &Path,
        model: &str,
        temperature: u32,
        response_model: &str,
    ) -> RunReport {
        let report = prompt_report_with_temperature(root, model, true, Some(temperature));
        let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
        for task in evidence["tasks"].as_array_mut().unwrap() {
            task["response_model"] = serde_json::json!(response_model);
        }
        std::fs::write(
            &evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite prompt evidence with a response_model override");
        report
    }

    /// Rewrite a persisted-and-reloadable prompt evidence fixture's one
    /// task's `rubric_hash` — proving two runs whose corpora declared
    /// different grading get a different `config_id`.
    fn prompt_report_with_rubric_hash(
        root: &Path,
        model: &str,
        temperature: u32,
        rubric_hash: &str,
    ) -> RunReport {
        let report = prompt_report_with_temperature(root, model, true, Some(temperature));
        let evidence_path = Path::new(&report.evals[0].artifacts[1]).to_path_buf();
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(&evidence_path).unwrap()).unwrap();
        for task in evidence["tasks"].as_array_mut().unwrap() {
            task["rubric_hash"] = serde_json::json!(rubric_hash);
        }
        std::fs::write(
            &evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite prompt evidence with a rubric_hash override");
        report
    }

    #[test]
    fn two_runs_with_different_grader_configs_get_distinct_config_ids() {
        // Same model/temp/max/prompt in every other respect -- only the
        // corpus's declared grading (rubric_hash) differs. A grader change
        // must never masquerade as "the same config" in history/compare.
        let root = temp_dir("scoring-identity");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_rubric_hash(&root, "test/model-a", 0, "fnv1a64:contains-check"),
        )
        .expect("persist run with the original grader");

        let list_a = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs after first persist");
        let config_id_a = list_a.runs[0].config_id.clone();

        let root_b = temp_dir("scoring-identity-b");
        let mut report_b =
            prompt_report_with_rubric_hash(&root_b, "test/model-a", 0, "fnv1a64:regex-check");
        // Persist into the SAME db as a second run of "the same benchmark".
        report_b.output_dir = root_b.join("test-model-a-v2").display().to_string();
        persist_report(&db, &report_b).expect("persist run with a changed grader");

        let list_after = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs after second persist");
        assert_eq!(list_after.runs.len(), 2);
        let config_ids: std::collections::HashSet<&str> = list_after
            .runs
            .iter()
            .map(|run| run.config_id.as_str())
            .collect();
        assert_eq!(
            config_ids.len(),
            2,
            "a grader/rubric change must force a distinct config_id: {config_ids:?}"
        );
        assert!(config_ids.contains(config_id_a.as_str()));
    }

    #[test]
    fn identical_grader_configs_share_the_same_config_id() {
        // Sanity check for the previous test: with NOTHING else different,
        // two runs of the same fixture must land in the same config
        // namespace -- the scoring_id is deterministic, not incidental noise.
        let root = temp_dir("scoring-identity-stable");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_rubric_hash(&root, "test/model-a", 0, "fnv1a64:contains-check"),
        )
        .expect("persist first run");

        let root_b = temp_dir("scoring-identity-stable-b");
        let mut report_b =
            prompt_report_with_rubric_hash(&root_b, "test/model-a", 0, "fnv1a64:contains-check");
        report_b.output_dir = root_b.join("second").display().to_string();
        persist_report(&db, &report_b).expect("persist second run");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 2);
        assert_eq!(
            list.runs[0].config_id, list.runs[1].config_id,
            "identical grader configs must share one config_id"
        );
    }
    #[test]
    fn legacy_prompt_without_rubric_hash_keeps_config_id_shape() {
        let root = temp_dir("scoring-identity-legacy");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read prompt evidence"),
        )
        .expect("prompt evidence is JSON");
        for task in evidence["tasks"].as_array_mut().expect("task array") {
            task.as_object_mut()
                .expect("task object")
                .remove("rubric_hash");
        }
        std::fs::write(evidence_path, serde_json::to_string(&evidence).unwrap())
            .expect("rewrite legacy prompt evidence");
        persist_report(&db, &report).expect("persist legacy prompt report");

        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list legacy prompt run");
        assert_eq!(runs.runs.len(), 1);
        assert_eq!(
            runs.runs[0].config_id,
            "prompt:open_router:test/model-a:temp=0:max=8:prompt=fnv1a64:test"
        );
        assert!(!runs.runs[0].config_id.contains(":scoring="));
        assert_eq!(system_prompt_hash(&runs.runs[0].config_id), "fnv1a64:test");
    }

    #[test]
    fn score_history_warns_on_response_model_drift_for_the_same_requested_slug() {
        let root = temp_dir("history-drift");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
        )
        .expect("persist first run");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2025"),
        )
        .expect("persist second run");

        let history =
            score_history(&db, "prompt-smoke-v0", "test/model-a").expect("query score history");
        assert_eq!(history.points.len(), 2);
        let warning = history
            .response_model_drift_warning
            .expect("drift across two distinct response models must warn");
        assert!(warning.contains("test/model-a"), "{warning}");
        assert!(warning.contains("provider/model-a-2024"), "{warning}");
        assert!(warning.contains("provider/model-a-2025"), "{warning}");
    }

    #[test]
    fn score_history_is_silent_when_response_models_agree() {
        let root = temp_dir("history-no-drift");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
        )
        .expect("persist first run");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
        )
        .expect("persist second run");

        let history =
            score_history(&db, "prompt-smoke-v0", "test/model-a").expect("query score history");
        assert_eq!(history.points.len(), 2);
        assert!(
            history.response_model_drift_warning.is_none(),
            "identical response models across the history must not warn"
        );
    }

    #[test]
    fn compare_configs_warns_on_response_model_drift_for_the_same_requested_slug() {
        let root = temp_dir("compare-drift");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
        )
        .expect("persist temp=0 run");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 1, "provider/model-a-2025"),
        )
        .expect("persist temp=1 run");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 2);
        let config_a = list
            .runs
            .iter()
            .find(|run| run.response_model.as_deref() == Some("provider/model-a-2024"))
            .expect("2024 run")
            .config_id
            .clone();
        let config_b = list
            .runs
            .iter()
            .find(|run| run.response_model.as_deref() == Some("provider/model-a-2025"))
            .expect("2025 run")
            .config_id
            .clone();

        let comparison = compare_configs(&db, "prompt-smoke-v0", &config_a, &config_b, 0.05, false)
            .expect("compare configs");
        let warning = comparison
            .response_model_drift_warning
            .expect("both sides requested test/model-a but saw different response models");
        assert!(warning.contains("test/model-a"), "{warning}");
    }

    #[test]
    fn compare_configs_does_not_warn_when_the_requested_models_genuinely_differ() {
        // "test/model-a" vs "test/model-b" is an intentional comparison of
        // two different models -- not drift, even if their response models
        // also differ (they always will, being different models).
        let root = temp_dir("compare-no-drift-different-models");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
        )
        .expect("persist left run");
        persist_report(
            &db,
            &prompt_report_with_response_model(&root, "test/model-b", 0, "provider/model-b-2024"),
        )
        .expect("persist right run");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert!(
            comparison.response_model_drift_warning.is_none(),
            "comparing two genuinely different requested models is not drift"
        );
    }

    // ---- backlog 974: attribution refusal ---------------------------------

    #[test]
    fn compare_configs_labels_model_delta_when_only_model_differs() {
        let root = temp_dir("attrib-model-delta");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
        persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.attribution, "model_delta");
        assert!(comparison.attribution_note.is_none());
    }

    #[test]
    fn compare_configs_labels_prompt_delta_when_only_system_prompt_differs() {
        let root = temp_dir("attrib-prompt-delta");
        let db = root.join("runs.sqlite");
        let left = prompt_report(&root, "test/model", false);
        set_system_prompt_hash(&left, "fnv1a64:skill-off");
        persist_report(&db, &left).expect("persist prompt-off run");
        let right_root = temp_dir("attrib-prompt-delta-right");
        let right = prompt_report(&right_root, "test/model", true);
        set_system_prompt_hash(&right, "fnv1a64:skill-on");
        persist_report(&db, &right).expect("persist prompt-on run");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list prompt variant runs");
        assert_eq!(list.runs.len(), 2);
        let mut configs: Vec<String> = list.runs.iter().map(|run| run.config_id.clone()).collect();
        configs.sort();
        assert_ne!(configs[0], configs[1]);
        assert!(configs[0].contains(":prompt="));
        let comparison =
            compare_configs(&db, "prompt-smoke-v0", &configs[0], &configs[1], 0.05, true)
                .expect("compare prompt variants");
        assert_eq!(comparison.attribution, "prompt_delta");
        assert!(comparison.attribution_note.is_none());
        assert!(comparison.paired.is_some(), "shared task rows stay paired");
    }

    #[test]
    fn compare_configs_ignores_tracked_results_for_paired_outcomes() {
        let root = temp_dir("compare-tracked-nonscoring");
        let db = root.join("runs.sqlite");
        let left = prompt_report(&root, "test/model-a", true);
        add_tracked_result(&left, "style", false);
        persist_report(&db, &left).expect("persist left");
        let right = prompt_report(&root, "test/model-b", true);
        add_tracked_result(&right, "style", true);
        persist_report(&db, &right).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.left.successes, 1);
        assert_eq!(comparison.right.successes, 1);
        assert_eq!(comparison.delta_point, Some(0.0));
        let paired = comparison.paired.expect("shared gate task is paired");
        assert_eq!(paired.b, 0);
        assert_eq!(paired.c, 0);
    }

    #[test]
    fn compare_configs_labels_harness_delta_when_only_harness_differs() {
        let root = temp_dir("attrib-harness-delta");
        let db = root.join("runs.sqlite");
        let left = prompt_report(&root, "test/model-a", false);
        set_harness_and_tools(&left, "claude-code", &[]);
        persist_report(&db, &left).expect("persist left");

        let right_root = temp_dir("attrib-harness-delta-right");
        let mut right = prompt_report(&right_root, "test/model-a", true);
        right.output_dir = right_root.join("second").display().to_string();
        set_harness_and_tools(&right, "codex", &[]);
        persist_report(&db, &right).expect("persist right");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        let config_left = list
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("claude-code"))
            .expect("left run")
            .config_id
            .clone();
        let config_right = list
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("codex"))
            .expect("right run")
            .config_id
            .clone();

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.attribution, "harness_delta");
        assert!(comparison.attribution_note.is_none());
    }

    #[test]
    fn compare_configs_labels_config_delta_when_model_and_harness_both_differ() {
        let root = temp_dir("attrib-config-delta");
        let db = root.join("runs.sqlite");
        let left = prompt_report(&root, "test/model-a", false);
        set_harness_and_tools(&left, "claude-code", &[]);
        persist_report(&db, &left).expect("persist left");
        let right = prompt_report(&root, "test/model-b", true);
        set_harness_and_tools(&right, "codex", &[]);
        persist_report(&db, &right).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.attribution, "config_delta");
        let note = comparison
            .attribution_note
            .expect("config_delta carries a note explaining which axes differed");
        assert!(note.contains("model"), "{note}");
        assert!(note.contains("harness"), "{note}");
    }

    #[test]
    fn compare_configs_refuses_a_multi_axis_comparison_under_strict_mode() {
        let root = temp_dir("attrib-strict-refuse");
        let db = root.join("runs.sqlite");
        let left = prompt_report(&root, "test/model-a", false);
        set_harness_and_tools(&left, "claude-code", &[]);
        persist_report(&db, &left).expect("persist left");
        let right = prompt_report(&root, "test/model-b", true);
        set_harness_and_tools(&right, "codex", &[]);
        persist_report(&db, &right).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            true,
        )
        .expect("compare configs");
        assert_eq!(comparison.comparison_kind, "attribution_refused");
        assert_eq!(comparison.attribution, "config_delta");
        assert!(
            comparison.paired.is_none(),
            "a strict-refused comparison must not carry a paired verdict a findings journal \
             could read as a signal"
        );
        assert!(comparison.resolution.is_none());
        assert_eq!(comparison.common_tasks, 0);
    }

    #[test]
    fn compare_configs_does_not_refuse_a_single_axis_comparison_under_strict_mode() {
        // Strict mode only refuses the unattributable (config_delta) case --
        // a clean model_delta or harness_delta comparison is exactly the
        // kind of comparison compare exists to make, strict or not.
        let root = temp_dir("attrib-strict-allow");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
        persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            true,
        )
        .expect("compare configs");
        assert_eq!(comparison.attribution, "model_delta");
        assert_ne!(comparison.comparison_kind, "attribution_refused");
        assert!(comparison.paired.is_some());
    }

    #[test]
    fn compare_configs_warns_on_resource_envelope_mismatch() {
        let root = temp_dir("envelope-mismatch");
        let db = root.join("runs.sqlite");
        // Distinct agents so the two runs land under distinct config_ids --
        // otherwise the second `latest_for_config` query would just re-fetch
        // the first run's own row and trivially "match" its own envelope.
        persist_report(
            &db,
            &harbor_report_with_envelope(
                &root,
                "claude-code",
                "crucible-smoke",
                false,
                Some(serde_json::json!({"cpu_millicores": 2000, "memory_mb": 4096, "headroom_percent": 50})),
            ),
        )
        .expect("persist left");
        let right_root = temp_dir("envelope-mismatch-right");
        persist_report(
            &db,
            &harbor_report_with_envelope(
                &right_root,
                "codex",
                "crucible-smoke",
                true,
                Some(serde_json::json!({"cpu_millicores": 500, "memory_mb": 1024, "headroom_percent": 90})),
            ),
        )
        .expect("persist right");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 2);
        let config_left = list.runs[0].config_id.clone();
        let config_right = list.runs[1].config_id.clone();

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        let caveat = comparison
            .resource_envelope_caveat
            .expect("mismatched declared envelopes must caveat");
        assert!(caveat.contains("6"), "{caveat}");
    }

    #[test]
    fn compare_configs_caveats_a_small_delta_with_no_declared_envelope() {
        let root = temp_dir("envelope-undeclared-small-delta");
        let db = root.join("runs.sqlite");
        // Both runs pass (point=1.0 each) -- delta_point = 0.0, well under 3pp.
        persist_report(
            &db,
            &harbor_report_with_envelope(&root, "oracle", "crucible-smoke", true, None),
        )
        .expect("persist left");
        let right_root = temp_dir("envelope-undeclared-small-delta-right");
        persist_report(
            &db,
            &harbor_report_with_envelope(&right_root, "claude-code", "crucible-smoke", true, None),
        )
        .expect("persist right");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let config_left = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("oracle"))
            .expect("oracle run")
            .config_id
            .clone();
        let config_right = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("claude-code"))
            .expect("claude-code run")
            .config_id
            .clone();

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        let caveat = comparison
            .resource_envelope_caveat
            .expect("an undeclared envelope with a small delta must caveat");
        assert!(
            caveat.contains("6pp") || caveat.contains("6 percentage"),
            "{caveat}"
        );
    }

    #[test]
    fn compare_configs_is_silent_on_envelope_when_delta_is_large_and_undeclared() {
        let root = temp_dir("envelope-undeclared-large-delta");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &harbor_report_with_envelope(&root, "oracle", "crucible-smoke", false, None),
        )
        .expect("persist left");
        let right_root = temp_dir("envelope-undeclared-large-delta-right");
        persist_report(
            &db,
            &harbor_report_with_envelope(&right_root, "claude-code", "crucible-smoke", true, None),
        )
        .expect("persist right");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let config_left = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("oracle"))
            .expect("oracle run")
            .config_id
            .clone();
        let config_right = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("claude-code"))
            .expect("claude-code run")
            .config_id
            .clone();

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        assert!(
            comparison.resource_envelope_caveat.is_none(),
            "a large delta (1.0) swamps any plausible infra-noise explanation"
        );
    }

    #[test]
    fn compare_configs_is_silent_on_envelope_for_non_env_backed_comparisons() {
        let root = temp_dir("envelope-not-applicable");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist left");
        persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert!(
            comparison.resource_envelope_caveat.is_none(),
            "the resource-envelope axis only applies to env-backed (harbor_task) comparisons"
        );
    }

    #[test]
    fn a_run_with_a_trace_artifact_is_inspectable_via_show_run_without_rereading_the_evidence() {
        // Backlog 030's CLI/MCP inspection path: `crucible runs show` (and
        // the MCP `crucible_runs_show` tool that calls the same
        // `show_run`) must point at a run's trace the same way it already
        // points at `evidence_path`/`spec_path` — no separate viewer, just
        // the artifact-pointer discipline the rest of the ledger uses.
        let root = temp_dir("judge-trace-persist");
        let db = root.join("runs.sqlite");
        let report = agentic_judge_report(&root, "test/judge-model", false);
        persist_report(&db, &report).expect("persist judge report with a trace artifact");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("agentic-judge-smoke"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert!(
            list.runs[0].trace_path.is_some(),
            "list_runs surfaces the recognized trace pointer"
        );

        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        assert!(
            detail
                .artifacts
                .iter()
                .any(|artifact| artifact.kind == "trace"
                    && artifact.path.ends_with("agentic-judge-trace.json")),
            "the trace artifact is listed with kind \"trace\": {:?}",
            detail.artifacts
        );
        assert!(
            detail.run.trace_path.is_some(),
            "the stored run row carries a trace_path pointer"
        );
        let run_record = detail
            .run_record
            .as_ref()
            .expect("run record is materialized");
        assert_eq!(
            run_record["trace_path"].as_str(),
            detail.run.trace_path.as_deref(),
            "the durable RunRecord's trace_path matches the queried row"
        );

        // Follow the pointer: the trace is a real, parseable
        // `crucible.trace.v1` artifact with the failed verdict inspectable
        // without re-running the judge call.
        let trace_path = detail.run.trace_path.expect("trace_path is present");
        let trace: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&trace_path).expect("read trace file"))
                .expect("trace file is valid JSON");
        assert_eq!(trace["schema_version"], "crucible.trace.v1");
        assert_eq!(trace["steps"][1]["outcome"], "fail");
    }

    #[test]
    fn persists_prompt_run_rows_and_artifact_pointers() {
        let root = temp_dir("persist");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        let receipt = persist_report(&db, &report).expect("persist report");

        assert_eq!(receipt.run_records, 1);
        assert_eq!(receipt.prompt_task_results, 1);

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].benchmark_id, "prompt-smoke-v0");
        assert_eq!(list.runs[0].model.as_deref(), Some("test/model-a"));
        assert_eq!(list.runs[0].score_metric, "prompt_rubric_pass_rate");
        assert!(
            list.runs[0].config_id.contains("temp=0") && list.runs[0].config_id.contains("max=8"),
            "prompt config id preserves runner params: {}",
            list.runs[0].config_id
        );

        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        assert_eq!(detail.artifacts.len(), 2);
        assert_eq!(detail.prompt_tasks.len(), 1);
        assert_eq!(detail.prompt_tasks[0].task_id, "exact");
        assert_eq!(
            detail.prompt_tasks[0].class.as_deref(),
            Some("format_adherence")
        );
        assert_eq!(detail.prompt_tasks[0].input_units, Some(7));
        assert_eq!(
            detail.prompt_tasks[0].output_text.as_deref(),
            Some("crucible-smoke")
        );
        assert!(detail.prompt_tasks[0].tracked_results.is_empty());
        let card = detail
            .evaluation_card
            .as_ref()
            .expect("evaluation card is persisted");
        assert_eq!(card["schema_version"], "crucible.evaluation_card.v1");
        assert_eq!(card["provenance"]["model"], "test/model-a");
        assert_eq!(card["provenance"]["model_version"], "test/model-a");
        assert_eq!(card["provenance"]["temperature"], 0.0);
        assert_eq!(card["provenance"]["prompt_hash"], "fnv1a64:prompt");
        assert_eq!(card["provenance"]["rubric_hash"], "fnv1a64:rubric");
        assert!(
            card["provenance"].get("fixture_refs").is_none(),
            "fixtures are omitted when the spec declares none: {card}"
        );
        assert_eq!(card["cost_usd"], 0.0);
        assert!(
            card["timestamp"]
                .as_str()
                .expect("timestamp string")
                .ends_with('Z'),
            "timestamp is RFC3339 UTC: {card}"
        );

        let record = detail.run_record.as_ref().expect("run record is persisted");
        assert_eq!(record["schema_version"], "crucible.run_record.v1");
        assert_eq!(record["benchmark_id"], "prompt-smoke-v0");
        assert_eq!(record["score"]["metric"], "prompt_rubric_pass_rate");
        assert_eq!(record["evaluation_card"], *card);
    }

    #[test]
    fn persists_a_normalized_success_with_score_identity_and_cas_artifacts() {
        let root = temp_dir("normalized-success");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        persist_report(&db, &report).expect("persist successful report");

        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list normalized attempts");
        assert_eq!(attempts.attempts.len(), 1);
        let attempt = &attempts.attempts[0];
        assert_eq!(attempt.status, "completed");
        assert_eq!(attempt.outcome, "pass");
        assert!(attempt.quality_eligible);
        assert_eq!(attempt.score, Some(1.0));
        assert_eq!(attempt.cost_usd, Some(0.0));
        let detail =
            ledger::show_attempt(&db, &attempt.attempt_id).expect("show normalized attempt");
        assert_eq!(detail.attempt.eval_id, "prompt-smoke-v0");
        assert_eq!(detail.attempt.model.as_deref(), Some("test/model-a"));
        assert_eq!(detail.record["terminal"]["score"]["successes"], 1);
        assert_eq!(detail.record["terminal"]["usage"]["input_tokens"], 7);
        assert_eq!(detail.record["terminal"]["usage"]["output_tokens"], 3);
        assert_eq!(detail.record["terminal"]["usage"]["latency_ms"], 42);
        assert!(
            detail.definition["spec"]["runner"]["corpus"]
                .get("config")
                .is_some(),
            "definition identity preserves treatment config"
        );
        assert_eq!(
            detail.definition["spec"]["runner"]["corpus"]["config"]["system_prompt"],
            "prompt-one"
        );
        assert_eq!(detail.artifacts.len(), 2);
        assert!(detail
            .artifacts
            .iter()
            .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
        assert!(detail.requested_treatment["config_id"].as_str().is_some());
    }
    #[test]
    fn pre_registered_ordinary_attempt_is_reused_by_report_persistence() {
        let root = temp_dir("pre-registered-persistence");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        let spec_path = root.join("prompt-smoke-v0.json");
        let spec = crate::spec_run::load_spec(&spec_path).expect("load prompt fixture");
        let options = crate::spec_run::RunOptions::with_prompt_model("test/model-a");
        let registration =
            crate::spec_run::register_ordinary_attempt(&db, &spec, &spec_path, &options)
                .expect("register ordinary attempt")
                .expect("prompt registration");
        let terminal_outcome = typed_completed_outcome(&report.evals[0], true);
        let first =
            persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
                .expect("persist report using registration");
        let second =
            persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
                .expect("replay registered report");
        assert_eq!(first.invocation_id, second.invocation_id);
        let mut multi_eval = report.clone();
        multi_eval.evals.push(report.evals[0].clone());
        let error =
            persist_report_with_registration(&db, &multi_eval, &registration, &terminal_outcome)
                .expect_err("registered reports must be singleton");
        assert!(error.to_string().contains("exactly one eval"));
        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list normalized attempts");
        assert_eq!(attempts.attempts.len(), 1);
        assert_eq!(
            attempts.attempts[0].attempt_id,
            registration.identity.attempt_id
        );
        assert_eq!(attempts.attempts[0].status, "completed");
    }

    #[test]
    fn registered_terminal_truth_ignores_changed_optional_report_metadata() {
        let baseline_root = temp_dir("typed-terminal-baseline");
        let changed_root = temp_dir("typed-terminal-changed");
        let db = baseline_root.join("runs.sqlite");
        let baseline = agentic_judge_report_with_calibration(
            &baseline_root,
            "test/judge-model",
            "typed-terminal-licence",
            true,
        );
        let changed = agentic_judge_report_with_calibration(
            &changed_root,
            "test/judge-model",
            "typed-terminal-licence",
            true,
        );
        let changed_evidence_path = Path::new(&changed.evals[0].artifacts[1]);
        let mut changed_evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(changed_evidence_path).expect("read changed judge evidence"),
        )
        .expect("parse changed judge evidence");
        changed_evidence["calibration"]["unlocked"] = Value::Bool(false);
        changed_evidence["calibration"]["agreement"] = serde_json::json!(0.0);
        std::fs::write(
            changed_evidence_path,
            serde_json::to_string_pretty(&changed_evidence).expect("serialize changed evidence"),
        )
        .expect("change optional calibration metadata after execution");

        let registration = |attempt_id: &str| AttemptRegistration {
            identity: AttemptIdentity {
                attempt_id: attempt_id.to_string(),
                idempotency_key: attempt_id.to_string(),
                source: "crucible.spec_run".to_string(),
                benchmark_id: "agentic-judge-smoke".to_string(),
                task_id: None,
            },
            definition: NormalizedDefinition {
                eval_id: "agentic-judge-smoke".to_string(),
                schema_version: Some("crucible.eval_spec.v1".to_string()),
                definition: serde_json::json!({"task": "agentic-judge-smoke"}),
                source_repo: None,
                source_revision: None,
            },
            treatment: RequestedTreatment {
                model_provider: Some("open_router".to_string()),
                model_name: Some("test/judge-model".to_string()),
                reasoning_effort: None,
                harness_name: None,
                harness_version: None,
                composition: None,
                requested: serde_json::json!({
                    "runner_kind": "agentic_judge",
                    "model_name": "test/judge-model",
                }),
            },
            request_envelope: None,
        };
        let baseline_registration = registration("typed-terminal-baseline");
        let changed_registration = registration("typed-terminal-changed");
        ledger::register_attempt(&db, &baseline_registration).expect("register baseline attempt");
        ledger::register_attempt(&db, &changed_registration).expect("register changed attempt");

        let mut terminal_outcome = typed_completed_outcome(&baseline.evals[0], true);
        terminal_outcome.judge_calibration_status = Some("unlocked".to_string());
        persist_report_with_registration(&db, &baseline, &baseline_registration, &terminal_outcome)
            .expect("persist baseline typed outcome");
        persist_report_with_registration(&db, &changed, &changed_registration, &terminal_outcome)
            .expect("persist changed report with the same typed outcome");

        let baseline_detail = ledger::show_attempt(&db, &baseline_registration.identity.attempt_id)
            .expect("show baseline attempt");
        let changed_detail = ledger::show_attempt(&db, &changed_registration.identity.attempt_id)
            .expect("show changed attempt");
        assert_eq!(
            baseline_detail.attempt.status,
            changed_detail.attempt.status
        );
        assert_eq!(
            baseline_detail.attempt.outcome,
            changed_detail.attempt.outcome
        );
        assert_eq!(
            baseline_detail.attempt.quality_eligible,
            changed_detail.attempt.quality_eligible
        );
        assert_eq!(
            baseline_detail.attempt.failure_class,
            changed_detail.attempt.failure_class
        );
        assert_eq!(
            baseline_detail.attempt.failure_code,
            changed_detail.attempt.failure_code
        );
        assert_eq!(
            baseline_detail.attempt.retryable,
            changed_detail.attempt.retryable
        );
        assert_eq!(
            baseline_detail.attempt.treatment_digest,
            changed_detail.attempt.treatment_digest
        );
        assert_eq!(
            baseline_detail.requested_treatment,
            changed_detail.requested_treatment
        );
        assert_eq!(
            changed_detail.attempt.judge_calibration_status.as_deref(),
            Some("unlocked")
        );
        assert_eq!(changed_detail.attempt.status, "completed");
        assert_eq!(changed_detail.attempt.outcome, "pass");
        assert!(changed_detail.attempt.quality_eligible);
        assert_eq!(changed_detail.attempt.failure_class, None);
        assert_eq!(changed_detail.attempt.failure_code, None);
    }

    #[test]
    fn ordinary_system_prompt_changes_definition_digest() {
        let left_root = temp_dir("normalized-system-prompt-left");
        let db = left_root.join("runs.sqlite");
        let left = prompt_report(&left_root, "test/model-a", true);
        write_prompt_spec(Path::new(&left.evals[0].artifacts[0]), "prompt-left");
        persist_report(&db, &left).expect("persist left prompt identity");

        let right_root = temp_dir("normalized-system-prompt-right");
        let right = prompt_report(&right_root, "test/model-a", true);
        write_prompt_spec(Path::new(&right.evals[0].artifacts[0]), "prompt-right");
        persist_report(&db, &right).expect("persist right prompt identity");

        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list prompt identity attempts");
        assert_eq!(attempts.attempts.len(), 2);
        assert_ne!(
            attempts.attempts[0].definition_digest,
            attempts.attempts[1].definition_digest
        );
    }

    #[test]
    fn persists_a_failed_normalized_report_as_completed_fail() {
        let root = temp_dir("normalized-failure");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false))
            .expect("persist failed report");

        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list normalized attempts");
        assert_eq!(attempts.attempts.len(), 1);
        assert_eq!(attempts.attempts[0].status, "completed");
        assert_eq!(attempts.attempts[0].outcome, "fail");
        assert!(attempts.attempts[0].quality_eligible);
    }

    #[test]
    fn compatibility_failure_rolls_back_the_normalized_attempt() {
        let root = temp_dir("normalized-rollback");
        let db = root.join("runs.sqlite");
        let connection = open_initialized(&db).expect("open rollback database");
        connection
            .execute_batch(
                "CREATE TRIGGER reject_normalized_report_run
                 BEFORE INSERT ON run_records
                 BEGIN SELECT RAISE(ABORT, 'compatibility insert refused'); END;",
            )
            .expect("install compatibility failure trigger");
        drop(connection);

        let report = prompt_report(&root, "test/model-a", true);
        assert!(persist_report(&db, &report).is_err());
        let connection = Connection::open(&db).expect("reopen rollback database");
        let invocations: i64 = connection
            .query_row("SELECT count(*) FROM invocations", [], |row| row.get(0))
            .expect("count invocations");
        let attempts: i64 = connection
            .query_row("SELECT count(*) FROM eval_attempts", [], |row| row.get(0))
            .expect("count normalized attempts");
        assert_eq!(invocations, 0);
        assert_eq!(attempts, 0);
        let artifacts: i64 = connection
            .query_row("SELECT count(*) FROM eval_artifacts", [], |row| row.get(0))
            .expect("count artifact rows");
        assert_eq!(artifacts, 0);
        let report = ledger::verify(&db, Some(&ledger::artifacts_root(&db)))
            .expect("verify rolled-back persistence");
        assert!(report.ok, "rollback left integrity findings: {report:?}");
    }
    #[test]
    fn persists_prompt_tracked_results_without_changing_score() {
        let root = temp_dir("persist-tracked");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        add_tracked_result(&report, "style", false);
        persist_report(&db, &report).expect("persist report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs[0].successes, 1);
        assert_eq!(list.runs[0].n, 1);
        assert_eq!(list.runs[0].point, Some(1.0));

        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        assert_eq!(
            detail.prompt_tasks[0].tracked_results,
            vec![StoredTrackedCheck {
                id: "style".to_string(),
                passed: false,
            }]
        );
    }

    #[test]
    fn persists_harbor_run_rows_and_artifact_pointers() {
        let root = temp_dir("persist-harbor");
        let db = root.join("runs.sqlite");
        let report = harbor_report(&root, "oracle", "crucible-smoke", true);
        let receipt = persist_report(&db, &report).expect("persist report");

        assert_eq!(receipt.run_records, 1);
        assert_eq!(receipt.prompt_task_results, 0);
        assert_eq!(receipt.harbor_task_results, 1);

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].runner_kind, "harbor_task");
        assert_eq!(list.runs[0].score_metric, "harbor_reward_pass_rate");
        // Harbor's --agent selection is recorded as the harness identity —
        // the same concept prompt/judge runs already track for their model
        // harness, applied honestly to a real coding agent in a container.
        assert_eq!(list.runs[0].harness.as_deref(), Some("oracle"));
        assert!(
            list.runs[0].config_id.starts_with("harbor:oracle:"),
            "harbor config id names the agent: {}",
            list.runs[0].config_id
        );

        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        assert_eq!(detail.prompt_tasks.len(), 0);
        assert_eq!(detail.harbor_tasks.len(), 1);
        let task = &detail.harbor_tasks[0];
        assert_eq!(task.passed, Some(true));
        assert_eq!(task.reward, Some(1.0));
        assert_eq!(
            task.reward_breakdown_json,
            serde_json::json!({"reward": 1.0})
        );
        assert_eq!(task.agent_name, "oracle");
        assert_eq!(task.harbor_task_ref, "misty-step/crucible-smoke");
        assert_eq!(task.latency_ms, Some(13000));
        assert_eq!(task.verifier_summary.as_deref(), Some("1"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_harbor_aggregate_is_canonical_replayable_and_backup_safe() {
        let root = temp_dir("native-harbor-aggregate");
        let db = root.join("runs.sqlite");
        let report = harbor_report(&root, "oracle", "crucible-smoke", true);
        let aggregate_id = "native-harbor-aggregate";
        let registration = AttemptRegistration {
            identity: AttemptIdentity {
                attempt_id: aggregate_id.to_string(),
                idempotency_key: aggregate_id.to_string(),
                source: "native_harbor".to_string(),
                benchmark_id: report.evals[0].id.clone(),
                task_id: None,
            },
            definition: NormalizedDefinition {
                eval_id: report.evals[0].id.clone(),
                schema_version: Some("crucible.eval_spec.v1".to_string()),
                definition: serde_json::json!({"id": report.evals[0].id}),
                source_repo: None,
                source_revision: None,
            },
            treatment: RequestedTreatment {
                model_provider: None,
                model_name: None,
                reasoning_effort: None,
                harness_name: Some("oracle".to_string()),
                harness_version: Some("0.13.1".to_string()),
                composition: None,
                requested: serde_json::json!({
                    "runner_kind": "harbor_task",
                    "agent": "oracle",
                }),
            },
            request_envelope: None,
        };
        let terminal_outcome = typed_completed_outcome(&report.evals[0], true);

        let mut child = registration.clone();
        child.identity.attempt_id = "native-harbor-child".to_string();
        child.identity.idempotency_key = child.identity.attempt_id.clone();
        child.identity.task_id = Some("crucible-smoke".to_string());
        ledger::register_attempt(&db, &child).expect("register existing Harbor child");
        ledger::finalize_attempt(
            &db,
            &child,
            &terminal_outcome,
            Path::new(&report.output_dir),
        )
        .expect("finalize existing Harbor child");
        let child_before =
            ledger::show_attempt(&db, &child.identity.attempt_id).expect("show Harbor child");

        ledger::register_attempt(&db, &registration).expect("register Harbor aggregate");
        let first =
            persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
                .expect("persist native Harbor aggregate");
        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list Harbor attempts");
        assert_eq!(attempts.attempts.len(), 2);
        let aggregate = ledger::show_attempt(&db, aggregate_id).expect("show Harbor aggregate");
        assert_eq!(aggregate.attempt.task_id, None);
        assert_eq!(aggregate.attempt.status, "completed");
        assert_eq!(aggregate.artifacts.len(), report.evals[0].artifacts.len());
        assert!(aggregate
            .artifacts
            .iter()
            .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
        let child_after =
            ledger::show_attempt(&db, &child.identity.attempt_id).expect("show Harbor child");
        assert_eq!(child_after.record, child_before.record);
        assert_eq!(child_after.events.len(), child_before.events.len());

        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some(report.evals[0].id.as_str()),
                ..Default::default()
            },
        )
        .expect("list Harbor aggregate projection");
        let projected = show_run(&db, &runs.runs[0].run_id).expect("show Harbor projection");
        assert_eq!(projected.artifacts.len(), report.evals[0].artifacts.len());

        let cas = ledger::artifacts_root(&db);
        let preserved = aggregate
            .artifacts
            .iter()
            .map(|artifact| {
                let path = ledger::resolve_artifact_uri(&db, &cas, &artifact.cas_uri)
                    .expect("resolve aggregate artifact");
                (
                    artifact.sha256.clone(),
                    std::fs::read(path).expect("read aggregate artifact"),
                )
            })
            .collect::<BTreeMap<_, _>>();
        for source in &report.evals[0].artifacts {
            std::fs::remove_file(source).expect("delete loose Harbor output");
        }

        let second =
            persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
                .expect("replay native Harbor aggregate");
        assert_eq!(second.invocation_id, first.invocation_id);
        let replayed = ledger::show_attempt(&db, aggregate_id).expect("show replayed aggregate");
        assert_eq!(
            replayed.attempt.record_digest,
            aggregate.attempt.record_digest
        );

        let backup = root.join("backup");
        let backup_report = ledger::backup(&db, &cas, &backup).expect("backup Harbor aggregate");
        assert_eq!(backup_report.artifacts, preserved.len());
        let restored_db = root.join("restored/runs.sqlite");
        let restored_cas = root.join("restored-artifacts");
        ledger::restore(&backup, &restored_db, &restored_cas).expect("restore Harbor aggregate");
        let restored =
            ledger::show_attempt(&restored_db, aggregate_id).expect("show restored aggregate");
        assert_eq!(
            restored
                .artifacts
                .iter()
                .map(|artifact| artifact.sha256.as_str())
                .collect::<Vec<_>>(),
            aggregate
                .artifacts
                .iter()
                .map(|artifact| artifact.sha256.as_str())
                .collect::<Vec<_>>()
        );
        for artifact in restored.artifacts {
            let path = ledger::resolve_artifact_uri(&restored_db, &restored_cas, &artifact.cas_uri)
                .expect("resolve restored aggregate artifact");
            assert_eq!(
                std::fs::read(path).expect("read restored aggregate artifact"),
                preserved[&artifact.sha256]
            );
        }
    }

    #[test]
    fn persists_harbor_reliability_without_a_quality_outcome() {
        let root = temp_dir("persist-harbor-reliability");
        let db = root.join("runs.sqlite");
        let report = harbor_report(&root, "oracle", "quality-task", true);
        add_harbor_reliability_task(&report, "reliability-task");
        let receipt = persist_report(&db, &report).expect("persist report");
        assert_eq!(receipt.harbor_task_results, 2);

        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let detail = show_run(&db, &runs.runs[0].run_id).expect("show run");
        let reliability = detail
            .harbor_tasks
            .iter()
            .find(|task| task.task_id == "reliability-task")
            .expect("reliability row");
        assert_eq!(reliability.passed, None);
        assert_eq!(reliability.reward, None);
        assert_eq!(
            reliability.reliability_failure.as_ref().unwrap()["code"],
            "provider_rate_limited"
        );
        let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
            .expect("list normalized Harbor attempts");
        assert!(
            attempts.attempts.is_empty(),
            "legacy Harbor aggregate projections must not create a normalized attempt"
        );
    }
    #[test]
    fn harbor_declared_quality_true_cannot_override_missing_outcome_or_failure() {
        let root = temp_dir("persist-harbor-eligibility");
        let db = root.join("runs.sqlite");
        let report = harbor_report(&root, "oracle", "quality-task", true);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read Harbor evidence"),
        )
        .expect("Harbor evidence is JSON");
        evidence["tasks"]
            .as_array_mut()
            .expect("Harbor tasks")
            .extend([
                serde_json::json!({
                    "task_id": "missing-outcome",
                    "agent": "oracle",
                    "quality_eligible": true,
                    "passed": null,
                    "reward": null
                }),
                serde_json::json!({
                    "task_id": "declared-failure",
                    "agent": "oracle",
                    "quality_eligible": true,
                    "passed": true,
                    "reward": 1.0,
                    "reliability_failure": {
                        "code": "provider_rate_limited",
                        "retryable": true
                    }
                }),
                serde_json::json!({
                    "task_id": "declared-false",
                    "agent": "oracle",
                    "quality_eligible": false,
                    "passed": true,
                    "reward": 1.0
                }),
            ]);
        std::fs::write(
            evidence_path,
            serde_json::to_string_pretty(&evidence).unwrap(),
        )
        .expect("rewrite Harbor eligibility evidence");
        persist_report(&db, &report).expect("persist Harbor eligibility report");

        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor eligibility run");
        let detail = show_run(&db, &runs.runs[0].run_id).expect("show Harbor eligibility run");
        let missing = detail
            .harbor_tasks
            .iter()
            .find(|task| task.task_id == "missing-outcome")
            .expect("missing outcome row");
        assert_eq!(missing.passed, None);
        assert_eq!(missing.reward, None);
        assert_eq!(
            missing.reliability_failure.as_ref().unwrap()["code"],
            "harbor_outcome_missing"
        );

        let failure = detail
            .harbor_tasks
            .iter()
            .find(|task| task.task_id == "declared-failure")
            .expect("declared failure row");
        assert_eq!(failure.passed, None);
        assert_eq!(failure.reward, None);
        assert_eq!(
            failure.reliability_failure.as_ref().unwrap()["code"],
            "provider_rate_limited"
        );

        let declared_false = detail
            .harbor_tasks
            .iter()
            .find(|task| task.task_id == "declared-false")
            .expect("declared false row");
        assert_eq!(declared_false.passed, None);
        assert_eq!(declared_false.reward, None);
        assert_eq!(
            declared_false.reliability_failure.as_ref().unwrap()["code"],
            "harbor_outcome_missing"
        );
    }

    #[test]
    fn compares_harbor_runs_by_paired_mcnemar_over_shared_task_ids() {
        // Both runs use the fixed task id "crucible-smoke", and neither run
        // has any prompt_task_results rows — this exercises the fallback path
        // in compare_configs that reads harbor_task_results through the same
        // generalized paired_mcnemar<T: TaskOutcome> prompt runs use.
        let root = temp_dir("compare-harbor");
        let db = root.join("runs.sqlite");
        let left = harbor_report(&root, "oracle", "crucible-smoke", false);
        let right = harbor_report(&root, "claude-code", "crucible-smoke", true);
        add_harbor_reliability_task(&left, "shared-reliability");
        add_harbor_reliability_task(&right, "shared-reliability");
        persist_report(&db, &left).expect("persist left");
        persist_report(&db, &right).expect("persist right");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let config_left = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("oracle"))
            .expect("oracle run")
            .config_id
            .clone();
        let config_right = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("claude-code"))
            .expect("claude-code run")
            .config_id
            .clone();

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.comparison_kind, "paired_mcnemar");
        assert_eq!(comparison.common_tasks, 1);
        let paired = comparison.paired.expect("paired outcome present");
        // left failed & right passed on the one shared task: b = 0, c = 1.
        assert_eq!(paired.b, 0);
        assert_eq!(paired.c, 1);
    }
    #[test]
    fn compares_complete_harbor_cells_with_matching_non_three_task_sets() {
        let root = temp_dir("compare-harbor-non-three");
        let db = root.join("runs.sqlite");
        persist_report(
            &db,
            &harbor_report(&root, "oracle", "crucible-smoke", false),
        )
        .expect("persist left Harbor run");
        persist_report(&db, &harbor_report(&root, "oracle", "crucible-smoke", true))
            .expect("persist right Harbor run");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let left_run = runs
            .runs
            .iter()
            .find(|run| run.successes == 0)
            .expect("left Harbor run")
            .run_id
            .clone();
        let right_run = runs
            .runs
            .iter()
            .find(|run| run.successes == 1)
            .expect("right Harbor run")
            .run_id
            .clone();

        let conn = open_initialized(&db).expect("open Harbor comparison ledger");
        for (run_id, config_id, cell_id, composition, created_at) in [
            (
                &left_run,
                "harbor:non-three:left",
                "left-cell",
                "compose-a",
                1i64,
            ),
            (
                &right_run,
                "harbor:non-three:right",
                "right-cell",
                "compose-b",
                2i64,
            ),
        ] {
            let cell_run_id = format!("identity-campaign--{cell_id}");
            conn.execute(
                "UPDATE run_records
                 SET config_id = ?1, cell_id = ?2, cell_run_id = ?3,
                     task_set_size = 4, cell_status = 'complete'
                 WHERE run_id = ?4",
                params![config_id, cell_id, cell_run_id, run_id],
            )
            .expect("mark Harbor run as a complete four-task cell");
            conn.execute(
                "INSERT INTO runner_exchange_records (
                    invocation_id, exchange_id, task_id, repo, git_sha,
                    adapter_name, adapter_version, adapter_digest, candidate_kind,
                    harness, harness_version, status, started_at, finished_at,
                    request_json, result_json, created_at_unix_ms
                ) VALUES (?1, ?2, 'crucible-smoke', 'repo', 'sha', 'adapter', '1',
                    'adapter', 'agent', 'oracle', '17.2.11', 'success', 'start',
                    'finish', '{}', '{}', ?3)",
                params![
                    format!("invocation-{run_id}"),
                    format!("exchange-{run_id}"),
                    created_at,
                ],
            )
            .expect("insert Harbor exchange identity");
            let exchange_record_id = conn.last_insert_rowid();
            let mut receipt = serde_json::to_value(identity_receipt()).unwrap();
            receipt["crucible_run_id"] = Value::String(run_id.clone());
            receipt["cell_id"] = Value::String(cell_id.to_string());
            receipt["cell_run_id"] = Value::String(cell_run_id.clone());
            receipt["composition"] = Value::String(composition.to_string());
            receipt["task_set_size"] = Value::Number(4.into());
            receipt["task_id"] = Value::String("crucible-smoke".to_string());
            receipt["trial_id"] = Value::String(format!("trial-{run_id}"));
            receipt["comparison_task_digest"] = Value::Null;
            conn.execute(
                "INSERT INTO harness_census_receipts (
                    crucible_run_id, trial_id, campaign_id, cell_id, cell_run_id,
                    task_id, task_digest, comparison_task_digest, task_set_digest,
                    task_set_size, retry_policy_digest, agent_kwargs_base_digest,
                    exchange_record_id, request_ref, result_ref, receipt_json,
                    created_at_unix_ms
                ) VALUES (?1, ?2, 'identity-campaign', ?3, ?4, 'crucible-smoke',
                    'sha256:task', NULL, 'sha256:task-set', 4, 'sha256:retry',
                    'sha256:kwargs-base', ?5, 'request', 'result', ?6, ?7)",
                params![
                    run_id,
                    format!("trial-{run_id}"),
                    cell_id,
                    cell_run_id,
                    exchange_record_id,
                    serde_json::to_string(&receipt).unwrap(),
                    created_at,
                ],
            )
            .expect("insert non-three Harbor census receipt");
        }
        drop(conn);

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            "harbor:non-three:left",
            "harbor:non-three:right",
            0.05,
            false,
        )
        .expect("compare valid non-three Harbor cells");
        assert_eq!(comparison.comparison_kind, "paired_mcnemar");
        assert_eq!(comparison.common_tasks, 1);
        assert!(comparison.paired.is_some());
    }

    #[test]
    fn compares_harbor_runs_without_shared_task_ids_falls_back_to_unpaired_delta() {
        let root = temp_dir("compare-harbor-no-overlap");
        let db = root.join("runs.sqlite");
        persist_report(&db, &harbor_report(&root, "oracle", "task-a", true)).expect("persist left");
        persist_report(&db, &harbor_report(&root, "claude-code", "task-b", true))
            .expect("persist right");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("harbor-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list Harbor runs");
        let config_left = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("oracle"))
            .expect("oracle run")
            .config_id
            .clone();
        let config_right = runs
            .runs
            .iter()
            .find(|run| run.harness.as_deref() == Some("claude-code"))
            .expect("claude-code run")
            .config_id
            .clone();

        let comparison = compare_configs(
            &db,
            "harbor-smoke-v0",
            &config_left,
            &config_right,
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(
            comparison.comparison_kind,
            "latest_unpaired_descriptive_delta"
        );
        assert_eq!(comparison.common_tasks, 0);
        assert!(comparison.paired.is_none());
    }

    #[test]
    fn persist_report_reopens_an_existing_populated_db_without_data_loss() {
        // persist_report opens its own Connection per call (open_initialized),
        // so calling it twice against the same path is exactly the "reopen an
        // existing populated ledger" scenario a second `crucible run`
        // invocation hits in practice — not a simulated one.
        let root = temp_dir("reopen");
        let db = root.join("runs.sqlite");

        let first = prompt_report(&root, "test/model-a", true);
        persist_report(&db, &first).expect("persist first report into a fresh db");

        let second = prompt_report(&root, "test/model-b", false);
        persist_report(&db, &second)
            .expect("persist second report into the reopened, already-populated db");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs after reopen");
        assert_eq!(
            list.runs.len(),
            2,
            "both runs survive the reopen — init_schema's CREATE TABLE IF NOT \
             EXISTS does not clobber the first run's rows: {:?}",
            list.runs
        );
        let models: std::collections::HashSet<&str> = list
            .runs
            .iter()
            .filter_map(|run| run.model.as_deref())
            .collect();
        assert!(models.contains("test/model-a"), "{models:?}");
        assert!(models.contains("test/model-b"), "{models:?}");

        // Both rows are independently readable, not just listed — a reopen
        // that silently corrupted one run's detail rows while leaving the
        // summary row intact would slip past the count-only assertion above.
        for run in &list.runs {
            let detail = show_run(&db, &run.run_id).expect("show run after reopen");
            assert_eq!(detail.prompt_tasks.len(), 1);
        }
    }

    #[test]
    fn list_runs_respects_limit_and_offset() {
        let root = temp_dir("pagination");
        let db = root.join("runs.sqlite");

        // Five distinct runs under the same benchmark, persisted in order
        // model-0 .. model-4; created_at_unix_ms ties break on run_id DESC
        // (see the ORDER BY in list_runs), so seed a strictly increasing
        // ordinal into the config id via the model slug to make the expected
        // page order unambiguous without depending on wall-clock timing.
        for i in 0..5 {
            let report = prompt_report(&root, &format!("model-{i}"), true);
            persist_report(&db, &report).expect("persist report");
        }

        let unpaged = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list all runs");
        assert_eq!(
            unpaged.runs.len(),
            5,
            "no limit set means every matching row still comes back, unchanged from before pagination existed"
        );

        let page_one = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                limit: Some(2),
                offset: Some(0),
                ..Default::default()
            },
        )
        .expect("list first page");
        assert_eq!(page_one.runs.len(), 2, "limit=2 returns exactly 2 rows");

        let page_two = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                limit: Some(2),
                offset: Some(2),
                ..Default::default()
            },
        )
        .expect("list second page");
        assert_eq!(
            page_two.runs.len(),
            2,
            "offset=2, limit=2 returns the next 2 rows"
        );
        assert_ne!(
            page_one.runs[0].run_id, page_two.runs[0].run_id,
            "the second page does not repeat the first page's rows"
        );
        assert_ne!(
            page_one.runs[1].run_id, page_two.runs[0].run_id,
            "the second page does not repeat the first page's rows"
        );

        let page_three = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                limit: Some(2),
                offset: Some(4),
                ..Default::default()
            },
        )
        .expect("list third (partial) page");
        assert_eq!(
            page_three.runs.len(),
            1,
            "the last page only has the one remaining row"
        );

        let page_four = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                limit: Some(2),
                offset: Some(6),
                ..Default::default()
            },
        )
        .expect("list past the end");
        assert!(
            page_four.runs.is_empty(),
            "an offset past the last row returns no rows, not an error"
        );

        // Every row across the pages accounts for all 5 without duplicates.
        let mut paged_ids: Vec<&str> = page_one
            .runs
            .iter()
            .chain(page_two.runs.iter())
            .chain(page_three.runs.iter())
            .map(|run| run.run_id.as_str())
            .collect();
        paged_ids.sort_unstable();
        let mut unpaged_ids: Vec<&str> =
            unpaged.runs.iter().map(|run| run.run_id.as_str()).collect();
        unpaged_ids.sort_unstable();
        assert_eq!(
            paged_ids, unpaged_ids,
            "paging through with limit=2 covers exactly the same rows as the unpaged list"
        );
    }

    #[test]
    fn omitted_prompt_temperature_stays_absent_in_the_card() {
        let root = temp_dir("no-temperature");
        let db = root.join("runs.sqlite");
        let report = prompt_report_with_temperature(&root, "test/model-a", true, None);
        persist_report(&db, &report).expect("persist report");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        let card = detail
            .evaluation_card
            .as_ref()
            .expect("evaluation card is persisted");
        assert_eq!(card["provenance"]["model"], "test/model-a");
        assert!(
            card["provenance"].get("temperature").is_none(),
            "provider-default temperature must not be rewritten to 0.0: {card}"
        );
    }

    #[test]
    fn missing_fixture_spec_path_does_not_abort_persistence() {
        let root = temp_dir("missing-fixture-spec");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        let prompt_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(prompt_path).expect("read prompt evidence"),
        )
        .expect("prompt evidence is JSON");
        evidence["spec"] = serde_json::json!(root.join("missing-spec.json").display().to_string());
        std::fs::write(
            prompt_path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("rewrite prompt evidence");

        persist_report(&db, &report).expect("missing fixture refs do not abort persistence");
        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
        let card = detail
            .evaluation_card
            .as_ref()
            .expect("evaluation card is persisted");
        assert!(
            card["provenance"].get("fixture_refs").is_none(),
            "unreadable fixture refs are omitted: {card}"
        );
    }

    #[test]
    fn key_recall_does_not_materialize_pass_k_prompt_rows() {
        let root = temp_dir("key-recall-persist");
        let db = root.join("runs.sqlite");
        let report = pass_k_report(
            &root,
            "candidate-a",
            "arena-v2",
            "sha256:composition-a",
            2,
            true,
        );
        persist_report(&db, &report).expect("persist key-recall report");
        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("key-recall-v0"),
                ..Default::default()
            },
        )
        .expect("list key-recall run");
        assert_eq!(runs.runs.len(), 1);
        assert_eq!(
            runs.runs[0].config_id,
            pass_k_config_id(
                "review-arena",
                "arena-v2",
                "sha256:composition-a",
                "candidate-a",
            )
            .expect("compute execution identity")
        );
        let detail = show_run(&db, &runs.runs[0].run_id).expect("show key-recall run");
        assert!(detail.prompt_tasks.is_empty());
    }

    #[test]
    fn pass_k_config_identity_does_not_pool_candidate_labels_across_compositions() {
        let root = temp_dir("pass-k-config-identity");
        let db = root.join("runs.sqlite");
        let first = pass_k_report(
            &root.join("first"),
            "same-candidate-label",
            "arena-v1",
            "sha256:composition-a",
            2,
            true,
        );
        persist_report(&db, &first).expect("persist first composition");
        let second = pass_k_report(
            &root.join("second"),
            "same-candidate-label",
            "arena-v2",
            "sha256:composition-b",
            2,
            true,
        );
        persist_report(&db, &second).expect("persist second composition");

        let runs = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("key-recall-v0"),
                ..Default::default()
            },
        )
        .expect("list composition-specific configs");
        assert_eq!(runs.runs.len(), 2);
        assert_ne!(runs.runs[0].config_id, runs.runs[1].config_id);
        assert!(runs
            .runs
            .iter()
            .all(|run| run.config_id.starts_with("same-candidate-label:execution=")));
        let label_only = score_history(&db, "key-recall-v0", "same-candidate-label")
            .expect("querying mutable label alone is allowed but does not pool configs");
        assert!(label_only.points.is_empty());
    }

    #[test]
    fn compare_configs_uses_continuous_key_recall_delta() {
        let root = temp_dir("key-recall-comparison");
        let db = root.join("runs.sqlite");
        let left = pass_k_report(&root, "candidate-a", "arena-v1", "sha256:same", 2, false);
        let right = pass_k_report(&root, "candidate-b", "arena-v1", "sha256:same", 2, true);
        persist_report(&db, &left).expect("persist left key-recall run");
        persist_report(&db, &right).expect("persist right key-recall run");
        let left_config =
            pass_k_config_id("review-arena", "arena-v1", "sha256:same", "candidate-a")
                .expect("compute left config identity");
        let right_config =
            pass_k_config_id("review-arena", "arena-v1", "sha256:same", "candidate-b")
                .expect("compute right config identity");
        let comparison = compare_configs(
            &db,
            "key-recall-v0",
            &left_config,
            &right_config,
            0.05,
            false,
        )
        .expect("compare key-recall runs");
        assert_eq!(comparison.delta_point, Some(1.0));
        assert_eq!(comparison.comparison_kind, "key_recall_descriptive_delta");
        assert!(comparison.paired.is_none());
        assert!(comparison.resolution.is_none());
        assert!(comparison.note.contains("pr_review_key_recall"));
    }

    #[test]
    fn pass_k_persistence_rejects_missing_metric_or_k() {
        for (case, remove_field, expected) in [
            ("missing-metric", "metric", "pass_k.score.metric"),
            ("missing-k", "k", "pass_k.k"),
        ] {
            let root = temp_dir(case);
            let db = root.join("runs.sqlite");
            let report = pass_k_report(&root, "candidate-a", "arena-v1", "sha256:same", 2, true);
            let evidence_path = Path::new(&report.evals[0].artifacts[1]);
            let mut evidence: Value = serde_json::from_str(
                &std::fs::read_to_string(evidence_path).expect("read pass^k evidence"),
            )
            .expect("parse pass^k evidence");
            if remove_field == "metric" {
                evidence["pass_k"]["score"]
                    .as_object_mut()
                    .expect("score object")
                    .remove(remove_field);
            } else {
                evidence["pass_k"]
                    .as_object_mut()
                    .expect("pass_k object")
                    .remove(remove_field);
            }
            std::fs::write(evidence_path, evidence.to_string())
                .expect("rewrite malformed evidence");

            let error = persist_report(&db, &report).expect_err("malformed metric/k refused");
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn compares_latest_runs_by_model_as_a_paired_mcnemar_delta() {
        // Both fixtures use the fixed task id "exact", so the two runs share a
        // task and the comparison pairs on it instead of falling back.
        let root = temp_dir("compare");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
        persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(comparison.left.model.as_deref(), Some("test/model-a"));
        assert_eq!(comparison.right.model.as_deref(), Some("test/model-b"));
        assert_eq!(comparison.delta_point, Some(1.0));
        assert_eq!(comparison.comparison_kind, "paired_mcnemar");
        assert_eq!(comparison.common_tasks, 1);
        let paired = comparison.paired.expect("paired outcome present");
        // left failed & right passed on the one shared task: b = 0, c = 1.
        assert_eq!(paired.b, 0);
        assert_eq!(paired.c, 1);
        assert_eq!(
            paired.verdict,
            crucible_core::DeltaVerdict::InsideNoiseFloor,
            "a single discordant pair cannot clear any reasonable noise floor"
        );
        assert_eq!(comparison.class_breakdowns.len(), 1);
        let class = &comparison.class_breakdowns[0];
        assert_eq!(class.class, "format_adherence");
        assert_eq!(class.left_successes, 0);
        assert_eq!(class.left_n, 1);
        assert_eq!(class.right_successes, 1);
        assert_eq!(class.right_n, 1);
        assert!(class.paired.is_some());
    }

    #[test]
    fn compares_prompt_runs_by_class_breakdown() {
        let root = temp_dir("compare-by-class");
        let db = root.join("runs.sqlite");

        let left = prompt_report(&root, "test/model-a", false);
        let right = prompt_report(&root, "test/model-b", true);
        let left_path = Path::new(&left.evals[0].artifacts[1]);
        let right_path = Path::new(&right.evals[0].artifacts[1]);
        for (path, code_passed, logic_passed) in
            [(left_path, false, true), (right_path, true, true)]
        {
            let mut evidence: Value =
                serde_json::from_str(&std::fs::read_to_string(path).expect("read evidence"))
                    .expect("evidence is JSON");
            evidence["tasks"] = serde_json::json!([
                {
                    "task_id": "code-1",
                    "class": "code_output",
                    "prompt_hash": "fnv1a64:code-prompt",
                    "rubric_hash": "fnv1a64:code-rubric",
                    "passed": code_passed,
                    "output": "code",
                    "latency_ms": 1,
                    "requested_model": "test/model",
                    "response_model": "test/model"
                },
                {
                    "task_id": "logic-1",
                    "class": "arithmetic_logic",
                    "prompt_hash": "fnv1a64:logic-prompt",
                    "rubric_hash": "fnv1a64:logic-rubric",
                    "passed": logic_passed,
                    "output": "42",
                    "latency_ms": 1,
                    "requested_model": "test/model",
                    "response_model": "test/model"
                }
            ]);
            std::fs::write(
                path,
                format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
            )
            .expect("rewrite evidence");
        }

        persist_report(&db, &left).expect("persist left");
        persist_report(&db, &right).expect("persist right");
        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");

        assert_eq!(comparison.class_breakdowns.len(), 2);
        let by_class: HashMap<&str, &ClassComparison> = comparison
            .class_breakdowns
            .iter()
            .map(|row| (row.class.as_str(), row))
            .collect();
        let code = by_class["code_output"];
        assert_eq!(code.left_successes, 0);
        assert_eq!(code.left_n, 1);
        assert_eq!(code.right_successes, 1);
        assert_eq!(code.right_n, 1);
        assert_eq!(code.delta_point, Some(1.0));
        assert_eq!(code.common_tasks, 1);
        assert!(code.paired.is_some());

        let logic = by_class["arithmetic_logic"];
        assert_eq!(logic.left_successes, 1);
        assert_eq!(logic.right_successes, 1);
        assert_eq!(logic.delta_point, Some(0.0));
    }
    #[test]
    fn unknown_agentic_task_is_visible_but_excluded_from_quality_comparison() {
        let root = temp_dir("compare-unknown-agentic-task");
        let db = root.join("runs.sqlite");
        let mut left = agentic_judge_report_with_calibration(
            &root,
            "test/judge-a",
            "judge-licence:v2:test/judge-a:hash-a:hash-b:agentic-judge-smoke",
            true,
        );
        let mut right = agentic_judge_report_with_calibration(
            &root,
            "test/judge-b",
            "judge-licence:v2:test/judge-b:hash-a:hash-b:agentic-judge-smoke",
            true,
        );

        for report in [&mut left, &mut right] {
            let evidence_path = Path::new(&report.evals[0].artifacts[1]);
            let mut evidence: Value = serde_json::from_str(
                &std::fs::read_to_string(evidence_path).expect("read judge evidence"),
            )
            .expect("judge evidence is JSON");
            let mut pass = evidence["tasks"][0].clone();
            pass["class"] = serde_json::json!("judge_quality");
            pass["verdict"] = serde_json::json!("pass");
            let mut unknown = pass.clone();
            unknown["task_id"] = serde_json::json!("unknown-1");
            unknown["rubric_hash"] = serde_json::json!("fnv1a64:unknown-rubric");
            unknown["verdict"] = serde_json::json!("unknown");
            unknown["passed"] = serde_json::json!(false);
            unknown["output"] = serde_json::json!("VERDICT: UNKNOWN\nunclear");
            unknown["pass_k_all_trials_matched"] = serde_json::json!(false);
            evidence["tasks"] = serde_json::json!([pass, unknown]);
            evidence["score"]["successes"] = serde_json::json!(1);
            evidence["score"]["n"] = serde_json::json!(1);
            evidence["score"]["point"] = serde_json::json!(1.0);
            evidence["totals"]["tasks"] = serde_json::json!(2);
            evidence["totals"]["passed"] = serde_json::json!(1);
            evidence["totals"]["failed"] = serde_json::json!(0);
            std::fs::write(
                evidence_path,
                format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
            )
            .expect("rewrite judge evidence");
        }

        persist_report(&db, &left).expect("persist left judge report");
        persist_report(&db, &right).expect("persist right judge report");
        let runs = list_runs(&db, RunListFilter::default()).expect("list judge runs");
        assert_eq!(runs.runs.len(), 2);
        let left_run = runs
            .runs
            .iter()
            .find(|run| run.model.as_deref() == Some("test/judge-a"))
            .expect("left judge run");
        let detail = show_run(&db, &left_run.run_id).expect("show left judge run");
        assert_eq!(detail.prompt_tasks.len(), 2);
        let pass = detail
            .prompt_tasks
            .iter()
            .find(|task| task.task_id == "real-1")
            .expect("decisive task remains queryable");
        assert!(pass.quality_eligible);
        assert!(
            serde_json::to_value(pass)
                .expect("serialize decisive task")
                .get("quality_eligible")
                .is_none(),
            "decisive row JSON keeps the legacy field set"
        );
        let unknown = detail
            .prompt_tasks
            .iter()
            .find(|task| task.task_id == "unknown-1")
            .expect("unknown task remains queryable");
        assert!(!unknown.quality_eligible);
        assert!(!unknown.passed);
        assert_eq!(unknown.evidence_json["verdict"], "unknown");
        assert_eq!(
            serde_json::to_value(unknown).expect("serialize unknown task")["quality_eligible"],
            false
        );

        let comparison = compare_configs(
            &db,
            "agentic-judge-smoke",
            "test/judge-a",
            "test/judge-b",
            0.05,
            false,
        )
        .expect("compare judge runs");
        assert_eq!(comparison.comparison_kind, "paired_mcnemar");
        assert_eq!(comparison.common_tasks, 1);
        let paired = comparison.paired.expect("paired decisive task");
        assert_eq!(paired.b, 0);
        assert_eq!(paired.c, 0);
        let class = comparison
            .class_breakdowns
            .iter()
            .find(|class| class.class == "judge_quality")
            .expect("eligible judge class");
        assert_eq!(class.left_successes, 1);
        assert_eq!(class.left_n, 1);
        assert_eq!(class.right_successes, 1);
        assert_eq!(class.right_n, 1);
        assert_eq!(class.common_tasks, 1);
    }

    #[test]
    fn compares_latest_runs_without_shared_tasks_falls_back_to_unpaired_delta() {
        let root = temp_dir("compare-unpaired");
        let db = root.join("runs.sqlite");

        let left = prompt_report(&root, "test/model-a", false);
        let left_evidence_path = Path::new(&left.evals[0].artifacts[1]);
        let mut left_evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(left_evidence_path).expect("read left evidence"),
        )
        .expect("left evidence is JSON");
        left_evidence["tasks"][0]["task_id"] = serde_json::json!("left-only");
        std::fs::write(
            left_evidence_path,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&left_evidence).unwrap()
            ),
        )
        .expect("rewrite left evidence with a distinct task id");
        persist_report(&db, &left).expect("persist left");
        persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

        let comparison = compare_configs(
            &db,
            "prompt-smoke-v0",
            "test/model-a",
            "test/model-b",
            0.05,
            false,
        )
        .expect("compare configs");
        assert_eq!(
            comparison.comparison_kind,
            "latest_unpaired_descriptive_delta"
        );
        assert_eq!(comparison.common_tasks, 0);
        assert!(comparison.paired.is_none());
    }

    #[test]
    fn db_write_path_inside_checkout_must_stay_under_runs() {
        let err = validate_db_write_path(Path::new("crucible-runs.sqlite"))
            .expect_err("repo-local DB outside runs is rejected");
        assert!(
            err.to_string().contains("runs/"),
            "error points callers at the gitignored runs tree: {err}"
        );
        let cwd = std::env::current_dir().expect("current dir");
        validate_db_write_path(&cwd.join("tracked.sqlite"))
            .expect_err("absolute repo-local DB outside runs is rejected");
        validate_db_write_path(Path::new("runs/local/crucible-runs.sqlite"))
            .expect("repo-local DB under runs is allowed");
    }

    #[test]
    fn opening_the_run_ledger_sets_a_nonzero_busy_timeout() {
        // Every `open_initialized` call opens its own short-lived Connection
        // (list_runs, show_run, persist_report, compare_configs each open
        // independently), so concurrent readers/writers against the same
        // sqlite file are a real, not theoretical, contention path. Without a
        // busy_timeout pragma, SQLITE_BUSY surfaces immediately instead of
        // rusqlite retrying for a bounded window.
        let root = temp_dir("busy-timeout");
        let db = root.join("runs.sqlite");
        let conn = open_initialized(&db).expect("open a fresh run ledger");
        let busy_timeout_ms: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .expect("read the busy_timeout pragma back");
        assert_eq!(
            busy_timeout_ms, RUN_LEDGER_BUSY_TIMEOUT_MS as i64,
            "run ledger connections must set the explicit busy_timeout, not rely on an implicit default"
        );
    }

    #[test]
    fn parse_timestamp_bound_accepts_rfc3339_and_bare_date() {
        let rfc3339 = parse_timestamp_bound("2026-07-01T00:00:00Z").expect("RFC3339 parses");
        let bare_date = parse_timestamp_bound("2026-07-01").expect("bare date parses");
        assert_eq!(
            rfc3339, bare_date,
            "a bare date is UTC midnight of the same instant as the equivalent RFC3339 timestamp"
        );

        let midday =
            parse_timestamp_bound("2026-07-01T12:30:00Z").expect("RFC3339 with a time parses");
        assert!(
            midday > rfc3339,
            "a later time of day on the same date parses to a later Unix ms value"
        );
    }

    #[test]
    fn persisted_timestamp_formatter_emits_exact_milliseconds() {
        let fractional = OffsetDateTime::parse("2026-08-10T19:04:24.123456789Z", &Rfc3339).unwrap();
        let whole_second = OffsetDateTime::parse("2026-08-10T19:04:24Z", &Rfc3339).unwrap();

        assert_eq!(rfc3339_millis(fractional), "2026-08-10T19:04:24.123Z");
        assert_eq!(rfc3339_millis(whole_second), "2026-08-10T19:04:24.000Z");
    }

    #[test]
    fn parse_timestamp_bound_rejects_an_empty_string() {
        let err = parse_timestamp_bound("").expect_err("an empty string is not a timestamp");
        let message = err.to_string();
        assert!(
            message.contains("invalid timestamp") && message.contains("\"\""),
            "error names the empty value and the field's expected shape: {message}"
        );
    }

    #[test]
    fn parse_timestamp_bound_rejects_garbage() {
        let err =
            parse_timestamp_bound("not-a-date").expect_err("garbage input is not a timestamp");
        let message = err.to_string();
        assert!(
            message.contains("not-a-date") && message.contains("RFC3339"),
            "error names the offending value and the accepted formats: {message}"
        );
    }

    /// Inject `harness`/`tool_allowlist` fields into a prompt report's
    /// already-written evidence JSON, the same post-hoc-mutation technique
    /// `compares_prompt_runs_by_class_breakdown` and
    /// `missing_fixture_spec_path_does_not_abort_persistence` already use to
    /// exercise evidence shapes `prompt_report`'s fixture doesn't cover.
    fn set_harness_and_tools(report: &RunReport, harness: &str, tools: &[&str]) {
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(evidence_path).expect("read evidence"))
                .expect("evidence is JSON");
        evidence["harness"] = serde_json::json!(harness);
        evidence["tool_allowlist"] = serde_json::json!(tools);
        std::fs::write(
            evidence_path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("rewrite evidence with harness/tool_allowlist");
    }

    /// Force a stored run's `created_at_unix_ms` to an exact value —
    /// deterministic control over insertion-order-independent tests
    /// (`score_history`/pivot ordering) instead of relying on real wall-clock
    /// gaps between sequential `persist_report` calls in the same test.
    fn set_created_at(db: &Path, run_id: &str, created_at_unix_ms: i64) {
        let conn = open_initialized(db).expect("open db for timestamp fixup");
        conn.execute(
            "UPDATE run_records SET created_at_unix_ms = ?1 WHERE run_id = ?2",
            params![created_at_unix_ms, run_id],
        )
        .expect("fixup created_at_unix_ms");
    }

    #[test]
    fn persists_harness_and_tool_allowlist_when_evidence_declares_them() {
        let root = temp_dir("harness-persist");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        set_harness_and_tools(&report, "claude-code", &["bash", "web_search"]);
        persist_report(&db, &report).expect("persist report with harness/tool_allowlist");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        assert_eq!(list.runs.len(), 1);
        let run = &list.runs[0];
        assert_eq!(run.harness.as_deref(), Some("claude-code"));
        assert_eq!(
            run.tool_allowlist,
            vec!["bash".to_string(), "web_search".to_string()]
        );
        assert!(
            run.config_id.contains("harness=claude-code"),
            "config identity encodes the recorded harness: {}",
            run.config_id
        );
        assert!(
            run.config_id.contains("tools="),
            "config identity encodes the recorded tool allowlist: {}",
            run.config_id
        );

        // show_run reads the same columns back, independent of list_runs.
        let detail = show_run(&db, &run.run_id).expect("show run");
        assert_eq!(detail.run.harness.as_deref(), Some("claude-code"));
        assert_eq!(
            detail.run.tool_allowlist,
            vec!["bash".to_string(), "web_search".to_string()]
        );
    }

    #[test]
    fn harness_and_tool_allowlist_are_absent_by_default_and_config_id_is_unchanged() {
        // A run whose evidence predates backlog 027 (no harness/tool_allowlist
        // keys at all — exactly what prompt_report's fixture already writes)
        // must still persist cleanly: the two new fields default to
        // absent/empty and the config_id string is byte-for-byte what it was
        // before this backlog landed, so no existing config identity shifts
        // under a ledger reopen.
        let root = temp_dir("harness-absent");
        let db = root.join("runs.sqlite");
        let report = prompt_report(&root, "test/model-a", true);
        persist_report(&db, &report).expect("persist report without harness/tool_allowlist");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs");
        let run = &list.runs[0];
        assert_eq!(run.harness, None);
        assert!(run.tool_allowlist.is_empty());
        assert!(
            !run.config_id.contains("harness=") && !run.config_id.contains("tools="),
            "config identity is unchanged when neither field is recorded: {}",
            run.config_id
        );
        assert!(
            run.config_id.contains("temp=0") && run.config_id.contains("max=8"),
            "existing config_id shape survives unchanged: {}",
            run.config_id
        );
    }

    #[test]
    fn run_list_filter_matches_by_harness() {
        let root = temp_dir("harness-filter");
        let db = root.join("runs.sqlite");
        let claude = prompt_report(&root, "test/model-a", true);
        set_harness_and_tools(&claude, "claude-code", &["bash"]);
        persist_report(&db, &claude).expect("persist claude-code run");

        let codex = prompt_report(&root, "test/model-b", true);
        set_harness_and_tools(&codex, "codex", &["apply_patch"]);
        persist_report(&db, &codex).expect("persist codex run");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                harness: Some("codex"),
                ..Default::default()
            },
        )
        .expect("list runs filtered by harness");
        assert_eq!(list.runs.len(), 1);
        assert_eq!(list.runs[0].model.as_deref(), Some("test/model-b"));
        assert_eq!(list.runs[0].harness.as_deref(), Some("codex"));
    }

    #[test]
    fn score_history_orders_points_oldest_first_for_one_config() {
        let root = temp_dir("history");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist run 1");
        persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run 2");
        persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run 3");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                ..Default::default()
            },
        )
        .expect("list runs to fix up timestamps");
        assert_eq!(list.runs.len(), 3);
        // Assign deterministic, deliberately-scrambled timestamps so the test
        // proves score_history sorts rather than happening to already be in
        // insertion order.
        let run_ids: Vec<&str> = list.runs.iter().map(|run| run.run_id.as_str()).collect();
        set_created_at(&db, run_ids[0], 3_000);
        set_created_at(&db, run_ids[1], 1_000);
        set_created_at(&db, run_ids[2], 2_000);

        let history = score_history(&db, "prompt-smoke-v0", "test/model-a").expect("score history");
        assert_eq!(history.benchmark, "prompt-smoke-v0");
        assert_eq!(history.config_query, "test/model-a");
        assert_eq!(history.points.len(), 3);
        assert_eq!(
            history
                .points
                .iter()
                .map(|p| p.created_at_unix_ms)
                .collect::<Vec<_>>(),
            vec![1_000, 2_000, 3_000],
            "points are ordered oldest to newest, not insertion order"
        );
        assert_eq!(history.points[0].run_id, run_ids[1]);
        assert_eq!(history.points[1].run_id, run_ids[2]);
        assert_eq!(history.points[2].run_id, run_ids[0]);
    }

    #[test]
    fn score_history_matches_a_bare_model_slug_like_compare_configs_does() {
        let root = temp_dir("history-model-slug");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run");

        // No richer config_id namespace was ever declared for this evidence,
        // so the config/model either-match rule (shared with compare_configs)
        // must let a bare model slug find the run.
        let history = score_history(&db, "prompt-smoke-v0", "test/model-a").expect("history");
        assert_eq!(history.points.len(), 1);
    }

    #[test]
    fn score_history_is_empty_for_an_unknown_config() {
        let root = temp_dir("history-empty");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist run");

        let history =
            score_history(&db, "prompt-smoke-v0", "test/model-nonexistent").expect("history");
        assert!(history.points.is_empty());
    }

    #[test]
    fn pivot_by_model_keeps_only_the_latest_run_per_model() {
        let root = temp_dir("pivot");
        let db = root.join("runs.sqlite");
        persist_report(&db, &prompt_report(&root, "test/model-a", false))
            .expect("persist model-a run 1 (older, failing)");
        persist_report(&db, &prompt_report(&root, "test/model-a", true))
            .expect("persist model-a run 2 (newer, passing)");
        persist_report(&db, &prompt_report(&root, "test/model-b", true))
            .expect("persist model-b run");

        let list = list_runs(
            &db,
            RunListFilter {
                benchmark: Some("prompt-smoke-v0"),
                model: Some("test/model-a"),
                ..Default::default()
            },
        )
        .expect("list model-a runs to fix up timestamps");
        assert_eq!(list.runs.len(), 2);
        // list_runs orders DESC, so [0] is whichever was inserted last; force
        // an explicit, unambiguous ordering regardless of real-clock timing.
        let (older_run_id, newer_run_id) =
            (list.runs[1].run_id.clone(), list.runs[0].run_id.clone());
        set_created_at(&db, &older_run_id, 1_000);
        set_created_at(&db, &newer_run_id, 2_000);

        let pivot =
            pivot_by_model(&db, "prompt-smoke-v0", None).expect("pivot across every harness");
        assert_eq!(pivot.benchmark, "prompt-smoke-v0");
        assert!(pivot.harness.is_none());
        assert_eq!(
            pivot.rows.len(),
            2,
            "one row per distinct model: {:?}",
            pivot.rows.iter().map(|r| &r.model).collect::<Vec<_>>()
        );
        let by_model: HashMap<&str, &PivotRow> = pivot
            .rows
            .iter()
            .map(|row| (row.model.as_deref().unwrap(), row))
            .collect();
        assert_eq!(by_model["test/model-a"].latest_run.run_id, newer_run_id);
        assert_eq!(
            by_model["test/model-b"].latest_run.model.as_deref(),
            Some("test/model-b")
        );
    }

    #[test]
    fn pivot_by_model_narrows_to_one_harness_when_given() {
        let root = temp_dir("pivot-harness");
        let db = root.join("runs.sqlite");
        let claude = prompt_report(&root, "test/model-a", true);
        set_harness_and_tools(&claude, "claude-code", &["bash"]);
        persist_report(&db, &claude).expect("persist claude-code run");

        let codex = prompt_report(&root, "test/model-b", true);
        set_harness_and_tools(&codex, "codex", &["apply_patch"]);
        persist_report(&db, &codex).expect("persist codex run");

        let pivot =
            pivot_by_model(&db, "prompt-smoke-v0", Some("codex")).expect("pivot narrowed to codex");
        assert_eq!(pivot.harness.as_deref(), Some("codex"));
        assert_eq!(pivot.rows.len(), 1);
        assert_eq!(pivot.rows[0].model.as_deref(), Some("test/model-b"));
        assert_eq!(pivot.rows[0].latest_run.harness.as_deref(), Some("codex"));
    }
    #[test]
    fn census_cell_accepts_three_terminal_quality_outcomes() {
        let receipt = |index: usize, quality_failure: bool| {
            let mut receipt = serde_json::json!({
                "campaign_id": "campaign",
                "cell_id": "harness-raw",
                "cell_run_id": "run-harness-raw",
                "cell_kind": "controlled",
                "harness": "harness",
                "harness_version": "v1",
                "composition": "controlled_raw",
                "row_id": "row",
                "cohort_id": "cohort",
                "model_requested": "openrouter/model",
                "effort_requested": "high",
                "provider_route_resolved": "openrouter/model",
                "provider_effort_resolved": "high",
                "stage_manifest_digest": "stage",
                "task_set_digest": "task-set",
                "task_set_size": 3,
                "retry_policy_digest": "retry",
                "agent_kwargs_base_digest": "base",
                "profile_digest": "profile",
                "context_digest": "context",
                "skill_digest": "skill",
                "mcp_digest": "mcp",
                "tool_manifest_digest": "tools",
                "network_mode": "public",
                "transport_network_mode": "allowlist",
                "network_enforcement": "docker_internal_mint_gateway",
                "task_network_enforcement": "docker_internal_network",
                "adapter_digest": "adapter",
                "agent_kwargs_digest": "kwargs",
                "composition_digest": "composition",
                "agent_allowed_hosts_digest": "hosts",
                "task_id": format!("fixture-{index}"),
                "trial_id": format!("trial-{index}"),
                "task_digest": format!("task-digest-{index}"),
                "comparison_task_digest": format!("comparison-{index}"),
                "trial_status": if quality_failure {
                    "quality_failure"
                } else {
                    "success"
                },
                "hard_pass": !quality_failure,
                "task_points": if quality_failure { 0.0 } else { 1.0 },
            });
            let object = receipt.as_object_mut().expect("receipt object");
            for (field, value) in [
                ("dockerfile_digest", "dockerfile"),
                ("gateway_digest", "gateway"),
                ("gateway_dockerfile_digest", "gateway-dockerfile"),
                ("compose_digest", "compose"),
            ] {
                object.insert(field.to_string(), Value::String(value.to_string()));
            }
            receipt
        };
        let input = CensusCellInput {
            receipts: (0..3).map(|index| receipt(index, false)).collect(),
            trusted: Some(true),
            cell_status: Some("complete".to_string()),
            successes: Some(3),
            n: Some(3),
            point: Some(1.0),
            lower: Some(0.438),
            upper: Some(1.0),
            confidence: Some(0.95),
            method: Some("wilson".to_string()),
        };
        let cell = census_cell_from_input("run-harness-raw".to_string(), input);
        assert!(cell.eligible);
        let mut mixed = cell.clone();
        mixed.task_scores[2].comparison_task_digest = "mixed-task-set".to_string();
        assert_ne!(census_task_identity(&cell), census_task_identity(&mixed));
        let mut execution_drift = cell.clone();
        execution_drift.task_scores[2].task_digest = "different-execution-digest".to_string();
        assert_eq!(
            census_task_identity(&cell),
            census_task_identity(&execution_drift)
        );
        let mut cells = Vec::new();
        for harness in ["harness-a", "harness-b", "harness-c"] {
            for (composition, digest) in [
                ("controlled_raw", "raw-composition"),
                ("controlled_enriched", "enriched-composition"),
            ] {
                let mut candidate = cell.clone();
                candidate.harness = harness.to_string();
                candidate.composition = composition.to_string();
                candidate.composition_digest = digest.to_string();
                candidate.adapter_digest = format!("adapter-{harness}");
                candidate.harness_version = format!("{harness}-v1");
                candidate.cell_run_id = format!("run-{harness}-{composition}");
                candidate.row_id = Some(format!("row-{harness}-{composition}"));
                if composition == "controlled_enriched" {
                    candidate.task_scores[2].trial_status = "quality_failure".to_string();
                    candidate.task_scores[2].hard_pass = Some(false);
                    candidate.task_scores[2].task_points = Some(0.0);
                    candidate.successes = 2;
                    candidate.point = Some(2.0 / 3.0);
                }
                cells.push(candidate);
            }
        }
        assert_eq!(cells.len(), 6);
        assert!(cells.iter().all(|candidate| candidate.eligible));
        let mut profile_mismatch = cells.clone();
        profile_mismatch[1].profile_digest = "different-profile".to_string();
        assert!(!census_pair_identity_match(&profile_mismatch));
        let comparisons = census_harness_comparisons(&cells, true);
        assert_eq!(comparisons.len(), 3);
        assert!(comparisons.iter().all(|comparison| {
            comparison.interval.interpretation == "descriptive_non_inferential"
                && comparison.winner.is_none()
                && comparison.shared_task_count == 3
                && comparison.point_delta.abs() > 0.0
                && !comparison.meets_target
        }));
        let pair_json = serde_json::to_value(&comparisons[0]).expect("serialize census pair");
        assert_eq!(pair_json["meets_target"], false);

        let input = CensusCellInput {
            receipts: (0..3).map(|index| receipt(index, index == 2)).collect(),
            trusted: Some(true),
            cell_status: Some("complete".to_string()),
            successes: Some(2),
            n: Some(3),
            point: Some(2.0 / 3.0),
            lower: Some(0.208),
            upper: Some(0.939),
            confidence: Some(0.95),
            method: Some("wilson".to_string()),
        };
        let cell = census_cell_from_input("run-harness-raw".to_string(), input);
        assert!(cell.eligible);
        assert_eq!(cell.task_scores[2].trial_status, "quality_failure");
        assert_eq!(cell.task_scores[2].hard_pass, Some(false));
        let mut reliability = receipt(0, false);
        reliability["trial_status"] = Value::String("reliability_failure".to_string());
        reliability["hard_pass"] = Value::Null;
        reliability["task_points"] = Value::Null;
        let mut receipts = (0..3)
            .map(|index| receipt(index, index == 2))
            .collect::<Vec<_>>();
        receipts[0] = reliability;
        let cell = census_cell_from_input(
            "run-harness-raw".to_string(),
            CensusCellInput {
                receipts,
                trusted: Some(true),
                cell_status: Some("complete".to_string()),
                successes: Some(2),
                n: Some(3),
                point: Some(2.0 / 3.0),
                lower: Some(0.208),
                upper: Some(0.939),
                confidence: Some(0.95),
                method: Some("wilson".to_string()),
            },
        );
        assert!(!cell.eligible);
        assert_eq!(cell.task_scores[0].trial_status, "reliability_failure");
        assert!(cell
            .eligibility_reasons
            .iter()
            .any(|reason| reason == "task_fixture-0_not_terminal_quality_outcome"));
    }
    #[test]
    fn census_comparison_serializes_target_fields_without_legacy_field() {
        let comparison = CensusComparison {
            schema_version: CENSUS_COMPARISON_SCHEMA,
            comparison_id: "comparison".to_string(),
            db: "db".to_string(),
            comparison_kind: "census_comparison",
            attribution: "config_delta",
            scope: "cross_harness",
            strictness: "exact_six_cell_controlled",
            shared_task_count: 3,
            interval: "descriptive",
            resolution: "underpowered",
            noise_floor_verdict: "underpowered",
            target_delta: 1.0,
            campaign_id: "campaign".to_string(),
            cohort_id: None,
            model_requested: None,
            effort_requested: None,
            provider_route_resolved: None,
            provider_effort_resolved: None,
            task_set_digest: None,
            task_set_size: None,
            stage_manifest_digest: None,
            cell_run_ids: Vec::new(),
            harness_comparisons: Vec::new(),
            expected_cell_count: 6,
            present_cell_count: 6,
            eligible_cell_count: 6,
            execution_complete: true,
            eligible: true,
            claim: None,
            note: "descriptive".to_string(),
            cells: Vec::new(),
        };
        let json = serde_json::to_value(comparison).expect("serialize census comparison");
        assert_eq!(json["target_delta"], 1.0);
        assert!(json.get("meets_target").is_none());
        assert!(json.get("resolvable_delta").is_none());
    }
    fn scored_eval_report() -> EvalReport {
        EvalReport {
            id: "key-recall".to_string(),
            title: "Key recall".to_string(),
            score: Score {
                metric: "pr_review_key_recall",
                successes: 1,
                n: 1,
                point: Some(1.0),
                lower: 0.0,
                upper: 1.0,
                confidence: 0.95,
                method: "Wilson",
            },
            pass_at_k: None,
            artifacts: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn typed_completed_outcome(eval: &EvalReport, allowed_for_quality: bool) -> TerminalOutcome {
        ordinary_terminal_outcome(OrdinaryTerminalInput {
            eval,
            reliability: None,
            allowed_for_quality,
            observed_model_provider: None,
            observed_model_name: None,
            observed_reasoning_effort: None,
            observed_harness_name: None,
            observed_harness_version: None,
            observed_composition: None,
            judge_calibration_status: None,
            usage: UsageFields::default(),
            decision: None,
        })
    }

    fn typed_reliability_outcome(class: &str, code: &str) -> TerminalOutcome {
        let eval = scored_eval_report();
        ordinary_terminal_outcome(OrdinaryTerminalInput {
            eval: &eval,
            reliability: Some((class.to_string(), code.to_string(), false)),
            allowed_for_quality: true,
            observed_model_provider: None,
            observed_model_name: None,
            observed_reasoning_effort: None,
            observed_harness_name: None,
            observed_harness_version: None,
            observed_composition: None,
            judge_calibration_status: None,
            usage: UsageFields::default(),
            decision: None,
        })
    }

    #[test]
    fn merge_spec_metadata_preserves_daedalus_failure_detail() {
        let mut metadata = EvidenceMetadata::default();
        merge_spec_metadata(
            &mut metadata,
            "task-results.json",
            &serde_json::json!({
                "runner": "key_recall",
                "spec": "key-recall.json",
                "reliability_failure": {
                    "task_id": "task",
                    "run_id": "run",
                    "trial": 0,
                    "class": "execution",
                    "stage": "run",
                    "code": "daedalus_execution_failed",
                    "retryable": false,
                    "detail": "runner failed"
                }
            }),
        )
        .expect("structured Daedalus signal parses");
        let failure = metadata
            .reliability_failure
            .expect("failure metadata is carried");
        assert_eq!(failure.class, "execution");
        assert_eq!(failure.code, "daedalus_execution_failed");
        assert_eq!(failure.detail, "runner failed");
    }

    #[test]
    fn typed_terminal_transition_classifies_daedalus_execution_failure() {
        let outcome = typed_reliability_outcome("execution", "daedalus_execution_failed");
        assert_eq!(outcome.status(), "failed");
        assert_eq!(outcome.outcome(), "unknown");
        assert!(!outcome.quality_eligible());
        assert_eq!(outcome.failure_class(), Some("execution"));
        assert_eq!(outcome.failure_code(), Some("daedalus_execution_failed"));
        assert_eq!(outcome.retryable(), Some(false));
        assert!(outcome.score().metric.is_none());
        assert!(outcome.score().point.is_none());
    }

    #[test]
    fn typed_terminal_transition_classifies_daedalus_input_failure() {
        let outcome = typed_reliability_outcome("input", "daedalus_scorer_failed");
        assert_eq!(outcome.status(), "invalid");
        assert_eq!(outcome.outcome(), "unknown");
        assert!(!outcome.quality_eligible());
        assert_eq!(outcome.failure_class(), Some("input"));
        assert_eq!(outcome.failure_code(), Some("daedalus_scorer_failed"));
        assert_eq!(outcome.retryable(), Some(false));
        assert!(outcome.score().metric.is_none());
        assert!(outcome.score().point.is_none());
    }

    #[test]
    fn census_bootstrap_interval_is_seed_robust_and_non_inferential() {
        let deltas = [-1.0, 0.0, 1.0];
        let seed = census_bootstrap_seed("harness");
        let interval = bootstrap_envelope(
            &deltas,
            |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64,
            1_000,
            0.95,
            seed,
            32,
        )
        .expect("non-empty bootstrap envelope");
        assert_eq!(interval.seeds, 32);
        assert_eq!(interval.resamples, 1_000);
        assert!(interval.lower <= interval.point && interval.point <= interval.upper);
        assert_eq!(census_bootstrap_seed("harness"), seed);
        assert_ne!(census_bootstrap_seed("other-harness"), seed);
    }
}
