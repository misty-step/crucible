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
pub(crate) mod ledger;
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
static INVOCATION_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug)]
struct EvidenceMetadata {
    runner_kind: Option<String>,
    config_id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    evidence_path: Option<String>,
    spec_path: Option<String>,
    /// Pointer to a `crucible.trace.v1` artifact recognized among this run's
    /// artifacts (backlog 030). `None` when no artifact carries that schema.
    trace_path: Option<String>,
    temperature: Option<f64>,
    max_output_units: Option<u64>,
    /// Agent harness identity, e.g. `claude-code` (backlog 027).
    harness: Option<String>,
    /// Tool ids available to the harness, stored as a JSON array string —
    /// the same shape [`StoredRun::tool_allowlist`] parses back out of.
    tool_allowlist: Option<String>,
    /// One structured Daedalus execution or scorer failure. Individual trial
    /// rows retain every detail; legacy report import also normalizes this field.
    reliability_failure: Option<ReliabilityFailure>,
    prompt_tasks: Vec<PromptTaskInsert>,
    /// Per-task Harbor outcomes, present when the evidence is
    /// `crucible.harbor_run_evidence.v1` (backlog/Powder crucible-034).
    harbor_tasks: Vec<HarborTaskInsert>,
    /// A judge's calibration measurement from this run, when the evidence is
    /// `crucible.agentic_judge_evidence.v1` and carries a non-null
    /// `calibration` (backlog 029). Upserted into `judge_licences` so a
    /// judge's unlock state is queryable across runs by
    /// [`crucible_core::judge_licence_key`], not recomputed from scratch and
    /// discarded each run.
    judge_licence: Option<JudgeLicenceInsert>,
    /// [`StoredRun::trusted`] (backlog 971): `true` unless this evidence is an
    /// `agentic_judge` run whose `calibration` was missing or
    /// `unlocked: false`. Set in [`EvidenceMetadata::default`] and only ever
    /// overridden downward by `merge_prompt_metadata` for a judge run — a run
    /// with no judge evidence at all never has a reason to distrust itself.
    trusted: bool,
    /// [`StoredRun::scoring_id`] (backlog 974): the grader/scoring-method
    /// identity already folded into `config_id` — carried as its own field
    /// too so `compare_configs` can test "did only the scoring axis differ"
    /// without parsing the `config_id` string. Empty for runner kinds this
    /// does not apply to (`harbor_task`).
    scoring_id: String,
    /// [`StoredRun::resource_envelope`] (backlog 974): the raw
    /// [`crucible_core::ResourceEnvelope`] JSON declared by an env-backed
    /// (`harbor_task`) run's sandbox config, when one was declared. `None`
    /// for every other runner kind, and for a `harbor_task` run whose corpus
    /// author never configured one.
    resource_envelope: Option<String>,
    harbor_version: Option<String>,
    harbor_composition: Option<String>,
    harbor_reasoning_effort: Option<String>,
    harbor_network_authority: Option<String>,
    harbor_agent_kwargs_digest: Option<String>,
    harbor_agent_allowed_hosts_digest: Option<String>,
}

impl Default for EvidenceMetadata {
    fn default() -> Self {
        EvidenceMetadata {
            runner_kind: None,
            config_id: None,
            provider: None,
            model: None,
            evidence_path: None,
            spec_path: None,
            trace_path: None,
            temperature: None,
            max_output_units: None,
            harness: None,
            tool_allowlist: None,
            harbor_version: None,
            harbor_composition: None,
            harbor_reasoning_effort: None,
            harbor_network_authority: None,
            harbor_agent_kwargs_digest: None,
            harbor_agent_allowed_hosts_digest: None,
            reliability_failure: None,
            prompt_tasks: Vec::new(),
            harbor_tasks: Vec::new(),
            judge_licence: None,
            trusted: true,
            scoring_id: String::new(),
            resource_envelope: None,
        }
    }
}

#[derive(Debug, Clone)]
struct JudgeLicenceInsert {
    licence_key: String,
    judge_model: String,
    unlocked: bool,
    n: u64,
    agreement: f64,
    cohen_kappa: f64,
    false_positive_rate: f64,
    false_negative_rate: f64,
    unlock_threshold: f64,
    self_evaluation_bias_risk: bool,
    generator_id: Option<String>,
    calibration_json: String,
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

#[derive(Debug, Clone)]
struct PromptTaskInsert {
    task_id: String,
    class: Option<String>,
    pass_metric: Option<String>,
    pass_k: Option<u64>,
    passed: bool,
    quality_eligible: bool,
    latency_ms: Option<u64>,
    response_id: Option<String>,
    requested_model: Option<String>,
    response_model: Option<String>,
    prompt_hash: Option<String>,
    rubric_hash: Option<String>,
    tracked_results_json: String,
    input_units: Option<u64>,
    output_units: Option<u64>,
    total_units: Option<u64>,
    cost_usd: Option<f64>,
    output_text: Option<String>,
    evidence_json: String,
}

#[derive(Debug, Clone)]
struct HarborTaskInsert {
    task_id: String,
    comparison_task_digest: Option<String>,
    quality_eligible: bool,
    passed: bool,
    reward: f64,
    reward_breakdown_json: String,
    reliability_failure_json: Option<String>,
    agent_name: String,
    harbor_task_ref: String,
    latency_ms: Option<u64>,
    verifier_summary: Option<String>,
    artifacts_json: String,
    evidence_json: String,
}

/// Import a legacy run report and normalize its terminal fields from report
/// evidence. Registered ordinary execution must use
/// [`persist_report_with_registration`] with its typed terminal outcome.
pub fn persist_report(db_path: &Path, report: &RunReport) -> Result<PersistedReport> {
    persist_report_with_registrations(db_path, report, None, None)
}

/// Persist a report while reusing its pre-execution registration and canonical
/// typed terminal outcome.
pub(crate) fn persist_report_with_registration(
    db_path: &Path,
    report: &RunReport,
    registration: &AttemptRegistration,
    terminal_outcome: &TerminalOutcome,
) -> Result<PersistedReport> {
    persist_report_with_registrations(db_path, report, Some(registration), Some(terminal_outcome))
}

fn persist_report_with_registrations(
    db_path: &Path,
    report: &RunReport,
    registration: Option<&AttemptRegistration>,
    terminal_outcome: Option<&TerminalOutcome>,
) -> Result<PersistedReport> {
    validate_db_write_path(db_path)?;
    if registration.is_some() && report.evals.len() != 1 {
        bail!(
            "registered report cardinality must be exactly one eval (got {})",
            report.evals.len()
        );
    }
    if registration.is_some() != terminal_outcome.is_some() {
        bail!("registered report persistence requires one typed terminal outcome");
    }
    let mut conn = open_initialized(db_path)?;
    let report_json = serde_json::to_string(report).context("serializing run report")?;
    let invocation_id = match registration {
        Some(registration) => registered_invocation_id(registration),
        None => new_invocation_id(now_unix_ms()?),
    };
    let run_report_path = Path::new(&report.output_dir)
        .join("run-report.json")
        .display()
        .to_string();
    if registration.is_some() {
        let existing_json: Option<String> = conn
            .query_row(
                "SELECT report_json FROM invocations WHERE invocation_id = ?1",
                params![invocation_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing_json) = existing_json {
            if existing_json != report_json {
                bail!("registered invocation {invocation_id} conflicts with existing report JSON");
            }
            return existing_persisted_report(&conn, db_path, &invocation_id);
        }
    }
    let now_ms = now_unix_ms()?;
    let mut created = Vec::<ledger::CreatedCasObject>::new();
    let result = (|| -> Result<PersistedReport> {
        let staged_artifacts = report
            .evals
            .iter()
            .map(|eval| {
                let metadata = extract_metadata(eval)?;
                if metadata.runner_kind.as_deref() == Some("harbor_task") {
                    return Ok(Vec::new());
                }
                let paths = eval
                    .artifacts
                    .iter()
                    .map(|path| ArtifactPath {
                        kind: artifact_kind(path).to_string(),
                        path: PathBuf::from(path),
                        expected_sha256: None,
                        media_type: None,
                        required: true,
                    })
                    .collect::<Vec<_>>();
                ledger::stage_artifacts(db_path, &paths, &mut created)
            })
            .collect::<Result<Vec<_>>>()?;
        ledger::publish_staged_objects(&mut created)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("opening run-store transaction")?;
        tx.execute(
            "INSERT INTO invocations (
                invocation_id, created_at_unix_ms, output_dir, run_report_path,
                report_schema_version, report_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                invocation_id,
                now_ms,
                report.output_dir,
                run_report_path,
                report.schema_version,
                report_json
            ],
        )
        .context("inserting run invocation")?;

        let mut prompt_task_results = 0usize;
        let mut harbor_task_results = 0usize;
        for (index, eval) in report.evals.iter().enumerate() {
            let metadata = extract_metadata(eval)?;
            let run_id = format!("{}:{}", invocation_id, eval.id);
            let eval_json = serde_json::to_string(eval).context("serializing eval report")?;
            let runner_kind = metadata
                .runner_kind
                .clone()
                .unwrap_or_else(|| "built_in".to_string());
            let config_id = metadata
                .config_id
                .clone()
                .unwrap_or_else(|| "built-in".to_string());
            let (run_record, evaluation_card) = materialize_run_record(&MaterializeInput {
                eval,
                metadata: &metadata,
                run_id: &run_id,
                runner_kind: &runner_kind,
                config_id: &config_id,
                now_ms,
                output_dir: &report.output_dir,
                run_report_path: &run_report_path,
            })?;
            let run_record_json =
                serde_json::to_string(&run_record).context("serializing run record")?;
            let evaluation_card_json =
                serde_json::to_string(&evaluation_card).context("serializing evaluation card")?;
            // Store no response identity when tasks disagree or report none.
            let response_model = provenance_model_version(&metadata);
            // Factory-fleet ff-s1: best-effort git provenance, captured from the
            // spec file's containing directory (never the process CWD) so a
            // CLI/MCP invocation from anywhere still records the right repo.
            let (git_sha, repo) = git_provenance(metadata.spec_path.as_deref());
            let registration = registration
                .cloned()
                .unwrap_or_else(|| AttemptRegistration {
                    identity: AttemptIdentity {
                        attempt_id: format!("ordinary:{run_id}"),
                        idempotency_key: format!("ordinary:{run_id}"),
                        source: "crucible.persist_report".to_string(),
                        benchmark_id: eval.id.clone(),
                        task_id: None,
                    },
                    definition: normalized_definition(
                        eval,
                        report.schema_version,
                        &metadata,
                        repo.as_deref(),
                        git_sha.as_deref(),
                    ),
                    treatment: normalized_treatment(&metadata, &runner_kind, &config_id),
                    request_envelope: None,
                });
            let canonical_terminal = terminal_outcome
                .cloned()
                .unwrap_or_else(|| normalized_terminal_outcome(eval, &metadata));
            tx.execute(
                "INSERT INTO run_records (
                run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                config_id, provider, model, created_at_unix_ms, output_dir,
                run_report_path, evidence_path, spec_path, score_metric, successes,
                n, point, lower, upper, confidence, score_method, eval_json,
                harness, tool_allowlist, trace_path, trusted, response_model,
                scoring_id, resource_envelope, git_sha, repo
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28,
                ?29, ?30, ?31, ?32
            )",
                params![
                    run_id,
                    invocation_id,
                    to_i64(index)?,
                    eval.id,
                    eval.title,
                    runner_kind,
                    config_id,
                    metadata.provider,
                    metadata.model,
                    now_ms,
                    report.output_dir,
                    run_report_path,
                    metadata.evidence_path,
                    metadata.spec_path,
                    eval.score.metric,
                    to_i64(eval.score.successes)?,
                    to_i64(eval.score.n)?,
                    eval.score.point,
                    eval.score.lower,
                    eval.score.upper,
                    eval.score.confidence,
                    eval.score.method,
                    eval_json,
                    metadata.harness,
                    metadata.tool_allowlist,
                    metadata.trace_path,
                    metadata.trusted,
                    response_model,
                    metadata.scoring_id,
                    metadata.resource_envelope,
                    git_sha,
                    repo
                ],
            )
            .with_context(|| format!("inserting run record for {}", eval.id))?;

            for artifact in &eval.artifacts {
                tx.execute(
                    "INSERT INTO run_artifacts (run_id, path, kind)
                 VALUES (?1, ?2, ?3)",
                    params![run_id, artifact, artifact_kind(artifact)],
                )
                .with_context(|| format!("inserting artifact pointer {artifact}"))?;
            }

            tx.execute(
                "INSERT INTO run_record_materializations (
                run_id, run_record_schema_version, run_record_json,
                evaluation_card_schema_version, evaluation_card_json
            ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    run_id,
                    run_record.schema_version,
                    run_record_json,
                    evaluation_card.schema_version,
                    evaluation_card_json
                ],
            )
            .with_context(|| format!("inserting durable run record for {}", eval.id))?;

            if let Some(licence) = &metadata.judge_licence {
                upsert_judge_licence(&tx, licence, &run_id, now_ms)?;
            }

            for task in metadata.prompt_tasks {
                tx.execute(
                "INSERT INTO prompt_task_results (
                    run_id, task_id, task_class, passed, quality_eligible, latency_ms, response_id,
                    requested_model, response_model, prompt_hash, rubric_hash,
                    pass_metric, pass_k, tracked_results_json, prompt_tokens, completion_tokens, total_tokens,
                    cost_usd, output_text, evidence_json
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18, ?19, ?20
                )",
                params![
                    run_id,
                    task.task_id,
                    task.class,
                    if task.passed { 1i64 } else { 0i64 },
                    if task.quality_eligible { 1i64 } else { 0i64 },
                    opt_i64(task.latency_ms)?,
                    task.response_id,
                    task.requested_model,
                    task.response_model,
                    task.prompt_hash,
                    task.rubric_hash,
                    task.pass_metric,
                    opt_i64(task.pass_k)?,
                    task.tracked_results_json,
                    opt_i64(task.input_units)?,
                    opt_i64(task.output_units)?,
                    opt_i64(task.total_units)?,
                    task.cost_usd,
                    task.output_text,
                    task.evidence_json
                ],
            )
            .context("inserting prompt task result")?;
                prompt_task_results += 1;
            }

            for task in metadata.harbor_tasks {
                tx.execute(
                    "INSERT INTO harbor_task_results (
                    run_id, task_id, comparison_task_digest, passed, reward, reward_breakdown_json,
                    agent_name, harbor_task_ref, latency_ms, verifier_summary,
                    artifacts_json, quality_eligible, reliability_failure_json, evidence_json
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
                )",
                    params![
                        run_id,
                        task.task_id,
                        task.comparison_task_digest,
                        if task.passed { 1i64 } else { 0i64 },
                        task.reward,
                        task.reward_breakdown_json,
                        task.agent_name,
                        task.harbor_task_ref,
                        opt_i64(task.latency_ms)?,
                        task.verifier_summary,
                        task.artifacts_json,
                        if task.quality_eligible { 1i64 } else { 0i64 },
                        task.reliability_failure_json,
                        task.evidence_json
                    ],
                )
                .context("inserting harbor task result")?;
                harbor_task_results += 1;
            }
            if runner_kind != "harbor_task" {
                ledger::import_terminal_attempt(
                    &tx,
                    &registration,
                    &canonical_terminal,
                    &staged_artifacts[index],
                    now_ms,
                )
                .with_context(|| format!("importing normalized report attempt for {}", eval.id))?;
            }
        }
        tx.commit().context("committing run-store transaction")?;
        ledger::remove_staged_objects(&created)?;
        Ok(PersistedReport {
            schema_version: RUN_STORE_SCHEMA,
            db: db_path.display().to_string(),
            invocation_id,
            output_dir: report.output_dir.clone(),
            run_report: run_report_path,
            run_records: report.evals.len(),
            prompt_task_results,
            harbor_task_results,
        })
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if let Err(cleanup_error) = ledger::cleanup_created_objects(db_path, &created) {
                return Err(error.context(format!("CAS cleanup failed: {cleanup_error:#}")));
            }
            Err(error)
        }
    }
}
fn registered_invocation_id(registration: &AttemptRegistration) -> String {
    format!(
        "ordinary:{}",
        stable_hash_bytes([
            &b"crucible.ordinary.invocation.v1"[..],
            registration.identity.attempt_id.as_bytes(),
        ])
    )
}

fn existing_persisted_report(
    conn: &Connection,
    db_path: &Path,
    invocation_id: &str,
) -> Result<PersistedReport> {
    let (output_dir, run_report, run_records, prompt_task_results, harbor_task_results): (
        String,
        String,
        i64,
        i64,
        i64,
    ) = conn
        .query_row(
            "SELECT i.output_dir, i.run_report_path,
                    (SELECT COUNT(*) FROM run_records r
                     WHERE r.invocation_id = i.invocation_id),
                    (SELECT COUNT(*) FROM prompt_task_results p
                     JOIN run_records r ON r.run_id = p.run_id
                     WHERE r.invocation_id = i.invocation_id),
                    (SELECT COUNT(*) FROM harbor_task_results h
                     JOIN run_records r ON r.run_id = h.run_id
                     WHERE r.invocation_id = i.invocation_id)
             FROM invocations i
             WHERE i.invocation_id = ?1",
            params![invocation_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .context("querying existing run invocation")?;
    Ok(PersistedReport {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        invocation_id: invocation_id.to_string(),
        output_dir,
        run_report,
        run_records: usize::try_from(run_records).context("run record count is negative")?,
        prompt_task_results: usize::try_from(prompt_task_results)
            .context("prompt task count is negative")?,
        harbor_task_results: usize::try_from(harbor_task_results)
            .context("Harbor task count is negative")?,
    })
}

fn canonical_redacted_json<T: Serialize>(value: &T, label: &str) -> Result<String> {
    let value = serde_json::to_value(value).with_context(|| format!("serializing {label}"))?;
    let (value, _) = ledger::canonical_json(&value, label)?;
    serde_json::to_string(&value).with_context(|| format!("serializing redacted {label}"))
}
fn canonical_runner_exchange(
    conn: &Connection,
    registration: &AttemptRegistration,
) -> Result<Option<(RunnerExchangeRequest, RunnerExchangeResult)>> {
    let stored: Option<(String, String)> = conn
        .query_row(
            "SELECT status, record_json FROM eval_attempts WHERE attempt_id = ?1",
            params![registration.identity.attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("loading canonical Runner Exchange attempt")?;
    let Some((status, record_json)) = stored else {
        return Ok(None);
    };
    if !ledger::is_terminal_status(&status) {
        return Ok(None);
    }
    let record: Value =
        serde_json::from_str(&record_json).context("parsing canonical Runner Exchange record")?;
    if record.pointer("/terminal/status").and_then(Value::as_str) != Some(status.as_str()) {
        bail!("canonical Runner Exchange status conflicts with its terminal record")
    }
    let expected_request = registration
        .request_envelope
        .as_ref()
        .context("Runner Exchange registration has no request envelope")?;
    let stored_request = record
        .get("request_envelope")
        .context("canonical Runner Exchange attempt has no request envelope")?;
    if stored_request != expected_request {
        bail!(
            "Runner Exchange retry conflicts with canonical request for attempt {}",
            registration.identity.attempt_id
        )
    }
    let stored_request: RunnerExchangeRequest = serde_json::from_value(stored_request.clone())
        .context("deserializing canonical Runner Exchange request")?;
    let result: RunnerExchangeResult = serde_json::from_value(
        record
            .pointer("/terminal/result_envelope")
            .cloned()
            .context("canonical Runner Exchange attempt has no result envelope")?,
    )
    .context("deserializing canonical Runner Exchange result")?;
    if let Err(errors) = result.validate_against(&stored_request) {
        bail!("canonical Runner Exchange result is malformed: {errors:?}")
    }
    Ok(Some((stored_request, result)))
}

/// Claim a Runner Exchange execution, import a legacy terminal row, or replay a stored result.
pub(crate) fn begin_runner_exchange(
    db_path: &Path,
    request: &RunnerExchangeRequest,
) -> Result<(ledger::RegisteredAttempt, Option<RunnerExchangeResult>)> {
    let registration = crate::runner_exchange::ledger_registration(request)?;
    {
        let mut conn = open_initialized(db_path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin legacy Runner Exchange replay")?;
        let canonical_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM eval_attempts WHERE attempt_id = ?1)",
            params![registration.identity.attempt_id],
            |row| row.get(0),
        )?;
        let stored: Option<(String, String, String, String, String, String)> = if canonical_exists {
            None
        } else {
            tx.query_row(
                "SELECT MIN(request_json), MAX(request_json),
                        MIN(result_json), MAX(result_json), MIN(status), MAX(status)
                 FROM runner_exchange_records
                 WHERE invocation_id = ?1 AND exchange_id = ?2
                 HAVING COUNT(*) > 0",
                params![request.provenance.invocation_id, request.exchange_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .context("looking up legacy Runner Exchange result")?
        };
        if let Some((
            stored_request,
            max_request,
            stored_result,
            max_result,
            stored_status,
            max_status,
        )) = stored
        {
            if stored_request != max_request
                || stored_result != max_result
                || stored_status != max_status
            {
                bail!(
                    "conflicting legacy Runner Exchange rows for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let stored_request: RunnerExchangeRequest = serde_json::from_str(&stored_request)
                .context("deserializing legacy stored Runner Exchange request")?;
            let expected_request = serde_json::to_string(
                registration
                    .request_envelope
                    .as_ref()
                    .context("Runner Exchange registration has no request envelope")?,
            )
            .context("serializing Runner Exchange request envelope")?;
            if canonical_redacted_json(&stored_request, "legacy Runner Exchange request")?
                != expected_request
            {
                bail!(
                    "Runner Exchange retry conflicts with legacy stored request for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let result: RunnerExchangeResult = serde_json::from_str(&stored_result)
                .context("deserializing legacy stored Runner Exchange result")?;
            if let Err(errors) = result.validate_against(request) {
                bail!("legacy stored Runner Exchange result is malformed: {errors:?}")
            }
            if stored_status != exchange_status_label(result.status) {
                bail!(
                    "legacy stored Runner Exchange status conflicts with its result for invocation {} exchange {}",
                    request.provenance.invocation_id,
                    request.exchange_id
                )
            }
            let mut outcome = crate::runner_exchange::ledger_outcome(&result)?;
            outcome.missing_artifacts = outcome
                .artifacts
                .drain(..)
                .map(|artifact| ledger::MissingArtifact {
                    kind: artifact.kind,
                    path: artifact.path.to_string_lossy().into_owned(),
                    reason: "legacy Runner Exchange row has no canonical CAS reference".into(),
                })
                .collect();
            ledger::import_terminal_attempt(&tx, &registration, &outcome, &[], now_unix_ms()?)?;
        }
        tx.commit()
            .context("commit legacy Runner Exchange replay")?;
    }
    let registered = ledger::register_and_claim_attempt(db_path, &registration)?;
    let result = if ledger::is_terminal_status(&registered.status) {
        let conn = open_initialized(db_path)?;
        Some(
            canonical_runner_exchange(&conn, &registration)?
                .context("terminal Runner Exchange attempt has no canonical result")?
                .1,
        )
    } else {
        None
    };
    Ok((registered, result))
}

fn insert_runner_exchange_record(
    tx: &Transaction<'_>,
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
    serialized: (&str, &str),
    now_ms: i64,
    requested: (Option<&str>, Option<&str>),
    census_receipt: Option<&CanonicalTaskReceipt>,
) -> Result<i64> {
    let (request_json, result_json) = serialized;
    let (composition_requested, effort_requested) = requested;
    let error_code = result.error.as_ref().map(|error| error.code.as_str());
    let retryable = result
        .error
        .as_ref()
        .map(|error| i64::from(error.retryable));
    let (model_provider, model_name) = request
        .candidate
        .model
        .as_ref()
        .map_or((None, None), |model| {
            (Some(model.provider.as_str()), Some(model.name.as_str()))
        });
    tx.execute(
        "INSERT INTO runner_exchange_records (
            invocation_id, exchange_id, task_id, repo, git_sha, adapter_name,
            adapter_version, adapter_digest, candidate_kind, harness,
            harness_version, composition_requested, effort_requested,
            agent_kwargs_digest, agent_kwargs_base_digest,
            agent_allowed_hosts_digest, cell_id, cell_run_id, task_set_digest,
            comparison_task_digest, task_set_size, retry_policy_digest,
            model_provider, model_name, status, error_code, retryable,
            started_at, finished_at, request_json, result_json, created_at_unix_ms
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25,
            ?26, ?27, ?28, ?29, ?30, ?31, ?32
        )",
        params![
            request.provenance.invocation_id,
            request.exchange_id,
            request.task_id,
            request.provenance.repo,
            request.provenance.git_sha,
            request.adapter.name,
            request.adapter.version,
            request.adapter.digest,
            candidate_kind_label(request.candidate.kind),
            request.candidate.harness,
            request.candidate.harness_version,
            composition_requested,
            effort_requested,
            census_receipt.map(|receipt| receipt.agent_kwargs_digest.as_str()),
            census_receipt.map(|receipt| receipt.agent_kwargs_base_digest.as_str()),
            census_receipt.map(|receipt| receipt.agent_allowed_hosts_digest.as_str()),
            census_receipt.map(|receipt| receipt.cell_id.as_str()),
            census_receipt.map(|receipt| receipt.cell_run_id.as_str()),
            census_receipt.map(|receipt| receipt.task_set_digest.as_str()),
            census_receipt.map(|receipt| receipt.comparison_task_digest.as_str()),
            census_receipt.map(|receipt| receipt.task_set_size as i64),
            census_receipt.map(|receipt| receipt.retry_policy_digest.as_str()),
            model_provider,
            model_name,
            exchange_status_label(result.status),
            error_code,
            retryable,
            result.provenance.started_at,
            result.provenance.finished_at,
            request_json,
            result_json,
            now_ms,
        ],
    )
    .context("inserting runner exchange receipt")?;
    Ok(tx.last_insert_rowid())
}

/// Persist the compatibility projection inside the owning storage transaction.
fn persist_runner_exchange_projection_tx(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
) -> Result<i64> {
    let (request, result) = canonical_runner_exchange(tx, registration)?
        .context("Runner Exchange canonical attempt must be finalized before projection")?;
    let request_json = canonical_redacted_json(&request, "runner exchange request")?;
    let result_json = canonical_redacted_json(&result, "runner exchange result")?;
    let composition_requested = request
        .adapter_payload
        .as_object()
        .and_then(|payload| {
            payload
                .get("composition_requested")
                .or_else(|| payload.get("composition"))
        })
        .and_then(Value::as_str);
    let effort_requested = request.candidate.reasoning_effort.as_deref();
    let existing: Option<(i64, String, String)> = tx
        .query_row(
            "SELECT record_id, request_json, result_json
             FROM runner_exchange_records
             WHERE invocation_id = ?1 AND exchange_id = ?2
             ORDER BY record_id
             LIMIT 1",
            params![request.provenance.invocation_id, request.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("checking Runner Exchange projection idempotency")?;
    if let Some((record_id, stored_request, stored_result)) = existing {
        if stored_request != request_json || stored_result != result_json {
            bail!(
                "conflicting Runner Exchange projection for invocation {} exchange {}",
                request.provenance.invocation_id,
                request.exchange_id
            )
        }
        return Ok(record_id);
    }
    insert_runner_exchange_record(
        tx,
        &request,
        &result,
        (&request_json, &result_json),
        now_unix_ms()?,
        (composition_requested, effort_requested),
        None,
    )
}

/// Finalize canonical Runner Exchange data and project its legacy row atomically.
pub(crate) fn finalize_and_project_runner_exchange(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
) -> Result<ledger::FinalizedAttempt> {
    ledger::finalize_attempt_with(db_path, registration, outcome, source_root, |tx| {
        persist_runner_exchange_projection_tx(tx, registration).map(|_| ())
    })
}

/// Persist one completed Harbor trial as one normal run row, its deterministic
/// task outcome, immutable exchange envelopes, and one canonical census receipt.
/// Every insert shares one SQLite transaction; duplicate run/trial identities
/// fail before any evidence becomes visible.
fn harbor_receipt_config_id(receipt: &CanonicalTaskReceipt) -> String {
    let network_authority = [
        receipt.network_mode.as_str(),
        receipt.transport_network_mode.as_str(),
        receipt.network_enforcement.as_str(),
        receipt.task_network_enforcement.as_str(),
    ]
    .join("|");
    let identity = BTreeMap::from([
        ("harbor_version", receipt.harness_version.clone()),
        ("composition", receipt.composition.clone()),
        (
            "model_requested",
            receipt.model_requested.clone().unwrap_or_default(),
        ),
        (
            "model_resolved",
            receipt.provider_route_resolved.clone().unwrap_or_default(),
        ),
        (
            "reasoning_effort",
            receipt.effort_requested.clone().unwrap_or_default(),
        ),
        (
            "effort_resolved",
            receipt.provider_effort_resolved.clone().unwrap_or_default(),
        ),
        ("network_authority", network_authority),
        (
            "agent_kwargs_base_digest",
            receipt.agent_kwargs_base_digest.clone(),
        ),
        (
            "agent_allowed_hosts_digest",
            receipt.agent_allowed_hosts_digest.clone(),
        ),
        ("retry_policy_digest", receipt.retry_policy_digest.clone()),
        ("task_set_digest", receipt.task_set_digest.clone()),
        (
            "tool_manifest_digest",
            receipt.tool_manifest_digest.clone().unwrap_or_default(),
        ),
        ("task_set_size", receipt.task_set_size.to_string()),
    ]);
    format!(
        "harbor:{}:json={}",
        receipt.harness,
        serde_json::to_string(&identity).expect("Harbor identity map is serializable")
    )
}
fn content_ref_parts(field: &str, value: &str) -> Result<(String, String)> {
    let (digest, relative) = value
        .split_once('@')
        .with_context(|| format!("census receipt {field} must use a content reference"))?;
    let hex = digest
        .strip_prefix("sha256:")
        .with_context(|| format!("census receipt {field} must use sha256 content identity"))?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("census receipt {field} has an invalid sha256 content identity");
    }
    Ok((hex.to_ascii_lowercase(), relative.replace('\\', "/")))
}

fn content_ref_path(root: &Path, field: &str, value: &str) -> Result<PathBuf> {
    let (_, relative) = content_ref_parts(field, value)?;
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing census root {}", root.display()))?;
    let path = root.join(relative);
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("resolving census receipt {field} path {}", path.display()))?;
    if !path.starts_with(&root) {
        anyhow::bail!("census receipt {field} path escapes ingest root");
    }
    if !path.is_file() {
        anyhow::bail!(
            "census receipt {field} path is not a file: {}",
            path.display()
        );
    }
    Ok(path)
}

fn normalized_source_name(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn projected_content_ref(
    field: &str,
    value: &str,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<String> {
    let (hex, relative) = content_ref_parts(field, value)?;
    let expected_uri = format!("cas://sha256/{hex}");
    let artifact = staged
        .iter()
        .find(|artifact| {
            artifact.sha256.eq_ignore_ascii_case(&hex)
                && artifact
                    .source_name
                    .as_deref()
                    .map(normalized_source_name)
                    .as_deref()
                    == Some(relative.as_str())
        })
        .with_context(|| {
            format!(
                "census receipt {field} content object {value:?} was not staged by the canonical Harbor attempt"
            )
        })?;
    if artifact.cas_uri != expected_uri {
        bail!(
            "staged Harbor artifact {} has non-canonical CAS URI {}",
            artifact.sha256,
            artifact.cas_uri
        );
    }
    Ok(artifact.cas_uri.clone())
}

fn projected_optional_content_ref(
    field: &str,
    value: Option<&String>,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<Option<String>> {
    value
        .map(|value| projected_content_ref(field, value, staged))
        .transpose()
}

#[derive(Debug, Clone)]
struct ProjectedHarborRefs {
    request_ref: String,
    result_ref: String,
    failure_detail_ref: Option<String>,
    grader_receipt_ref: Option<String>,
    transcript_ref: Option<String>,
    evidence_refs: Vec<String>,
}

fn projected_harbor_refs(
    receipt: &CanonicalTaskReceipt,
    staged: &[crate::run_store::ledger::ArtifactReference],
) -> Result<ProjectedHarborRefs> {
    let request_ref = receipt
        .runner_exchange_request_ref
        .as_deref()
        .context("census receipt is missing runner exchange request reference")?;
    let result_ref = receipt
        .runner_exchange_result_ref
        .as_deref()
        .context("census receipt is missing runner exchange result reference")?;
    let evidence_refs = receipt
        .evidence_refs
        .iter()
        .map(|value| projected_content_ref("evidence_refs", value, staged))
        .collect::<Result<Vec<_>>>()?;
    Ok(ProjectedHarborRefs {
        request_ref: projected_content_ref("runner_exchange_request_ref", request_ref, staged)?,
        result_ref: projected_content_ref("runner_exchange_result_ref", result_ref, staged)?,
        failure_detail_ref: projected_optional_content_ref(
            "failure_detail_ref",
            receipt.failure_detail_ref.as_ref(),
            staged,
        )?,
        grader_receipt_ref: projected_optional_content_ref(
            "grader_receipt_ref",
            receipt.grader_receipt_ref.as_ref(),
            staged,
        )?,
        transcript_ref: projected_optional_content_ref(
            "transcript_ref",
            receipt.transcript_ref.as_ref(),
            staged,
        )?,
        evidence_refs,
    })
}

fn normalized_ref_digest(field: &str, value: &str) -> Result<String> {
    if let Some(hex) = value.strip_prefix("cas://sha256/") {
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("stored {field} has an invalid CAS digest");
        }
        return Ok(hex.to_ascii_lowercase());
    }
    content_ref_parts(field, value).map(|(hex, _)| hex)
}

fn same_ref_identity(field: &str, left: &str, right: &str) -> Result<bool> {
    Ok(normalized_ref_digest(field, left)? == normalized_ref_digest(field, right)?)
}

fn normalize_receipt_identity(value: &Value) -> Result<Value> {
    let mut value = value.clone();
    let object = value
        .as_object_mut()
        .context("census receipt identity must be a JSON object")?;
    for field in [
        "runner_exchange_request_ref",
        "runner_exchange_result_ref",
        "failure_detail_ref",
        "grader_receipt_ref",
        "transcript_ref",
    ] {
        if let Some(raw) = object.get(field).and_then(Value::as_str) {
            object.insert(
                field.to_string(),
                Value::String(format!(
                    "cas://sha256/{}",
                    normalized_ref_digest(field, raw)?
                )),
            );
        }
    }
    if let Some(refs) = object
        .get_mut("evidence_refs")
        .and_then(Value::as_array_mut)
    {
        for raw in refs.iter_mut() {
            let digest = raw
                .as_str()
                .with_context(|| "census receipt evidence_refs must contain strings")
                .and_then(|value| normalized_ref_digest("evidence_refs", value))?;
            *raw = Value::String(format!("cas://sha256/{digest}"));
        }
    }
    Ok(value)
}

fn canonical_stage_manifest_digest(root: &Path) -> Result<String> {
    let path = root.join("stage-manifest.json");
    let value: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("parsing {}", path.display()))?;
    canonical_json_sha256(&value, "stage manifest")
}

fn staged_identity_matches(field: &str, staged: Option<&Value>, receipt: Option<&Value>) -> bool {
    let staged = staged.filter(|value| !value.is_null());
    let receipt = receipt.filter(|value| !value.is_null());
    if field.ends_with("_digest") || matches!(field, "row_id" | "cohort_id" | "baseline_id") {
        return match (
            staged.and_then(Value::as_str),
            receipt.and_then(Value::as_str),
        ) {
            (Some(left), Some(right)) => {
                left.strip_prefix("sha256:").unwrap_or(left)
                    == right.strip_prefix("sha256:").unwrap_or(right)
            }
            _ => staged == receipt,
        };
    }
    staged == receipt
}

fn validate_staged_receipt_identity(root: &Path, receipt: &CanonicalTaskReceipt) -> Result<()> {
    let path = root.join("stage-manifest.json");
    let stage: Value = serde_json::from_slice(
        &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
    )
    .with_context(|| format!("parsing {}", path.display()))?;
    let cells = stage
        .get("cells")
        .and_then(Value::as_object)
        .context("stage manifest is missing immutable cells")?;
    let cell = cells
        .get(&receipt.cell_id)
        .and_then(Value::as_object)
        .with_context(|| format!("stage manifest has no cell {:?}", receipt.cell_id))?;
    let summary = cell
        .get("summary")
        .and_then(Value::as_object)
        .context("stage manifest cell is missing summary")?;
    let receipt_value = serde_json::to_value(receipt).context("serializing receipt identity")?;
    for field in [
        "cell_id",
        "cell_run_id",
        "cell_kind",
        "harness",
        "harness_version",
        "composition",
        "model_requested",
        "effort_requested",
        "provider_route_resolved",
        "provider_effort_resolved",
        "default_resolution_source",
        "effort_source",
        "row_id",
        "cohort_id",
        "baseline_id",
        "profile_digest",
        "task_set_digest",
        "task_set_size",
        "retry_policy_digest",
        "agent_kwargs_base_digest",
        "agent_kwargs_digest",
        "agent_allowed_hosts_digest",
        "composition_digest",
        "adapter_digest",
        "mcp_digest",
        "tool_manifest_digest",
        "network_mode",
        "transport_network_mode",
        "network_enforcement",
        "task_network_enforcement",
    ] {
        if !staged_identity_matches(field, summary.get(field), receipt_value.get(field)) {
            bail!("census receipt {field} does not match immutable stage cell");
        }
    }
    let tasks = cell
        .get("tasks")
        .and_then(Value::as_array)
        .context("stage manifest cell is missing tasks")?;
    if tasks.len() != receipt.task_set_size as usize {
        bail!("census receipt task_set_size does not match immutable stage task set");
    }
    let task = tasks
        .iter()
        .find(|value| {
            value.get("task_id").and_then(Value::as_str) == Some(receipt.task_id.as_str())
        })
        .context("stage manifest cell has no receipt task")?;
    for field in [
        "task_id",
        "task_digest",
        "dockerfile_digest",
        "gateway_digest",
        "gateway_dockerfile_digest",
        "compose_digest",
        "comparison_task_digest",
        "source_cluster",
        "context_manifest_digest",
        "context_pack_digest",
        "context_digest",
        "skill_digest",
        "grader_digest",
    ] {
        if field == "grader_digest" && receipt.grader_digest.is_none() {
            continue;
        }
        if !staged_identity_matches(field, task.get(field), receipt_value.get(field)) {
            bail!("census receipt {field} does not match immutable stage task");
        }
    }
    Ok(())
}
#[derive(Debug, Clone)]
pub(crate) struct PreparedHarborTrial {
    report_path: PathBuf,
    stage_manifest_digest: String,
}

/// Typed Harbor inputs for the legacy projection of one canonical attempt.
pub(crate) struct HarborTrialProjection<'a> {
    request: &'a RunnerExchangeRequest,
    result: &'a RunnerExchangeResult,
    receipt: &'a CanonicalTaskReceipt,
    trial: &'a Value,
    prevalidated: Option<&'a PreparedHarborTrial>,
}

impl<'a> HarborTrialProjection<'a> {
    pub(crate) fn new(
        request: &'a RunnerExchangeRequest,
        result: &'a RunnerExchangeResult,
        receipt: &'a CanonicalTaskReceipt,
        trial: &'a Value,
        prevalidated: Option<&'a PreparedHarborTrial>,
    ) -> Self {
        Self {
            request,
            result,
            receipt,
            trial,
            prevalidated,
        }
    }
}

pub(crate) fn prevalidate_harbor_trial(
    root: &Path,
    receipt: &CanonicalTaskReceipt,
) -> Result<PreparedHarborTrial> {
    let stage_manifest_digest = canonical_stage_manifest_digest(root)?;
    if receipt.stage_manifest_digest != stage_manifest_digest {
        anyhow::bail!("census receipt stage_manifest_digest identity does not match canonical stage-manifest.json");
    }
    validate_staged_receipt_identity(root, receipt)?;
    let report_ref = receipt
        .evidence_refs
        .first()
        .context("census receipt is missing its Harbor trial evidence reference")?;
    let report_path = content_ref_path(root, "run_report_path", report_ref)?;
    Ok(PreparedHarborTrial {
        report_path,
        stage_manifest_digest,
    })
}

fn persisted_harbor_trial(
    db_path: &Path,
    receipt: &CanonicalTaskReceipt,
    stage_manifest_digest: &str,
    exchange_record_id: i64,
    projected: &ProjectedHarborRefs,
) -> PersistedHarborTrial {
    PersistedHarborTrial {
        schema_version: RUN_STORE_SCHEMA,
        db: db_path.display().to_string(),
        run_id: receipt.cell_run_id.clone(),
        crucible_run_id: receipt.crucible_run_id.clone(),
        cell_id: receipt.cell_id.clone(),
        cell_run_id: receipt.cell_run_id.clone(),
        task_set_digest: receipt.task_set_digest.clone(),
        task_set_size: receipt.task_set_size,
        retry_policy_digest: receipt.retry_policy_digest.clone(),
        comparison_task_digest: receipt.comparison_task_digest.clone(),
        agent_kwargs_base_digest: receipt.agent_kwargs_base_digest.clone(),
        trial_id: receipt.trial_id.clone(),
        receipt_id: format!("{}:{}", receipt.campaign_id, receipt.trial_id),
        exchange_record_id,
        trial_status: receipt.trial_status.clone(),
        failure_class: receipt.failure_class.clone(),
        failure_detail_ref: projected.failure_detail_ref.clone(),
        failure_stage: receipt.failure_stage.clone(),
        failure_code: receipt.failure_code.clone(),
        request_ref: projected.request_ref.clone(),
        result_ref: projected.result_ref.clone(),
        stage_manifest_digest: stage_manifest_digest.to_string(),
        grader_receipt_ref: projected.grader_receipt_ref.clone(),
        transcript_ref: projected.transcript_ref.clone(),
        evidence_refs: projected.evidence_refs.clone(),
        row_id: receipt.row_id.clone(),
        cohort_id: receipt.cohort_id.clone(),
        baseline_id: receipt.baseline_id.clone(),
        profile_digest: receipt.profile_digest.clone(),
    }
}
struct CensusRunRecordInsert<'a> {
    receipt_json: &'a str,
    trial_json: &'a str,
    now_ms: i64,
    run_report_path: Option<&'a str>,
    run_report_cas_uri: Option<&'a str>,
    evidence_cas_uri: Option<&'a str>,
    has_reliability: bool,
}

fn ensure_census_run_record(
    tx: &Transaction<'_>,
    request: &RunnerExchangeRequest,
    receipt: &CanonicalTaskReceipt,
    insert: CensusRunRecordInsert<'_>,
) -> Result<bool> {
    let CensusRunRecordInsert {
        receipt_json,
        trial_json,
        now_ms,
        run_report_path,
        run_report_cas_uri,
        evidence_cas_uri,
        has_reliability,
    } = insert;

    let run_exists = tx
        .query_row(
            "SELECT 1 FROM run_records WHERE run_id = ?1",
            params![&receipt.cell_run_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let model_provider = request
        .candidate
        .model
        .as_ref()
        .map(|model| model.provider.as_str());
    let model_name = request
        .candidate
        .model
        .as_ref()
        .map(|model| model.name.as_str());
    let config_id = harbor_receipt_config_id(receipt);
    if run_exists {
        let matches = tx
            .query_row(
                "SELECT 1 FROM run_records
                 WHERE run_id = ?1
                   AND benchmark_id = ?2
                   AND title = ?1
                   AND runner_kind = 'harbor_task'
                   AND config_id = ?3
                   AND provider IS ?4
                   AND model IS ?5
                   AND harness IS ?6
                   AND (response_model IS ?7 OR response_model IS NULL OR ?7 IS NULL)
                   AND git_sha IS ?8
                   AND repo IS ?9
                   AND cell_id = ?10
                   AND cell_run_id = ?1
                   AND stage_manifest_digest = ?11
                   AND task_set_digest = ?12
                   AND task_set_size = ?13
                   AND retry_policy_digest = ?14
                   AND agent_kwargs_base_digest = ?15
                   AND score_metric = 'hard_pass'",
                params![
                    &receipt.cell_run_id,
                    &receipt.campaign_id,
                    config_id,
                    model_provider,
                    model_name,
                    &receipt.harness,
                    receipt.response_model_attestation.as_deref(),
                    &request.provenance.git_sha,
                    &request.provenance.repo,
                    &receipt.cell_id,
                    &receipt.stage_manifest_digest,
                    &receipt.task_set_digest,
                    receipt.task_set_size as i64,
                    &receipt.retry_policy_digest,
                    &receipt.agent_kwargs_base_digest,
                ],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !matches {
            bail!(
                "census cell_run_id {:?} collides with a different run identity",
                receipt.cell_run_id
            );
        }
        return Ok(true);
    }
    let run_report_path = run_report_path.context("missing census report path")?;
    let output_dir = Path::new(run_report_path)
        .parent()
        .map(|path| path.display().to_string())
        .context("census report path has no parent")?;
    let trial_value: Value = serde_json::from_str(trial_json)?;
    let trial_schema_version = trial_value
        .get("schema_version")
        .and_then(Value::as_str)
        .context("Harbor trial is missing schema_version")?;
    tx.execute(
        "INSERT OR IGNORE INTO invocations (invocation_id, created_at_unix_ms, output_dir,
         run_report_path, report_schema_version, report_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &request.provenance.invocation_id,
            now_ms,
            output_dir,
            run_report_path,
            trial_schema_version,
            trial_json,
        ],
    )?;
    tx.execute(
        "INSERT INTO run_records (
            run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
            config_id, provider, model, created_at_unix_ms, output_dir,
            run_report_path, evidence_path, spec_path, score_metric, successes, n, point,
            lower, upper, confidence, score_method, eval_json, harness, tool_allowlist,
            trace_path, trusted, response_model, scoring_id, resource_envelope, git_sha,
            repo, cell_id, cell_run_id, stage_manifest_digest, task_set_digest,
            comparison_task_digest, task_set_size, retry_policy_digest,
            agent_kwargs_base_digest, cell_status
         ) VALUES (?1, ?2, 0, ?3, ?4, 'harbor_task', ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, NULL, 'hard_pass', 0, 0, NULL, 0, 0, 0.95, 'wilson', ?12,
            ?13, '[]', NULL, 0, ?14, '', NULL, ?15, ?16, ?17, ?18, ?19, ?20,
            ?21, ?22, ?23, ?24, ?25)",
        params![
            &receipt.cell_run_id,
            &request.provenance.invocation_id,
            &receipt.campaign_id,
            &receipt.cell_run_id,
            config_id,
            model_provider,
            model_name,
            now_ms,
            output_dir,
            run_report_cas_uri,
            evidence_cas_uri,
            receipt_json,
            &receipt.harness,
            receipt.response_model_attestation.as_deref(),
            &request.provenance.git_sha,
            &request.provenance.repo,
            &receipt.cell_id,
            &receipt.cell_run_id,
            &receipt.stage_manifest_digest,
            &receipt.task_set_digest,
            &receipt.comparison_task_digest,
            receipt.task_set_size as i64,
            &receipt.retry_policy_digest,
            &receipt.agent_kwargs_base_digest,
            if has_reliability {
                "invalid"
            } else {
                "incomplete"
            },
        ],
    )?;
    Ok(true)
}

/// Persist one Harbor projection inside the owning storage transaction.
fn persist_harbor_trial_tx(
    tx: &Transaction<'_>,
    staged_artifacts: &[crate::run_store::ledger::ArtifactReference],
    request: &RunnerExchangeRequest,
    result: &RunnerExchangeResult,
    receipt: &CanonicalTaskReceipt,
    trial: &Value,
    prevalidated: Option<&PreparedHarborTrial>,
) -> Result<PersistedHarborTrial> {
    let db_path = Path::new(
        tx.path()
            .context("Harbor projection transaction has no database path")?,
    );
    receipt.validate().context("validating census receipt")?;
    if receipt.task_id != request.task_id {
        anyhow::bail!("census receipt task identity mismatch");
    }
    let projected = projected_harbor_refs(receipt, staged_artifacts)?;
    let now_ms = now_unix_ms()?;
    let receipt_json = serde_json::to_string(receipt).context("serializing census receipt")?;
    let trial_json = serde_json::to_string(trial).context("serializing Harbor trial")?;
    let request_json = canonical_redacted_json(request, "runner exchange request")?;
    let result_json = canonical_redacted_json(result, "runner exchange result")?;
    tx.execute_batch("PRAGMA defer_foreign_keys = ON")?;
    let mut identity_rows = Vec::new();
    let mut identity_statement = tx.prepare(
        "SELECT receipt_json, exchange_record_id, request_ref, result_ref
         FROM harness_census_receipts
         WHERE crucible_run_id = ?1 OR trial_id = ?2
         ORDER BY created_at_unix_ms",
    )?;
    let rows = identity_statement.query_map(
        params![&receipt.crucible_run_id, &receipt.trial_id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    for row in rows {
        identity_rows.push(row?);
    }
    drop(identity_statement);
    if let Some((existing_json, exchange_record_id, existing_request_ref, existing_result_ref)) =
        identity_rows.into_iter().next()
    {
        let existing_receipt: CanonicalTaskReceipt =
            serde_json::from_str(&existing_json).context("parsing existing census receipt")?;
        let existing_value = normalize_receipt_identity(&serde_json::to_value(&existing_receipt)?)?;
        let receipt_value = normalize_receipt_identity(&serde_json::to_value(receipt)?)?;
        if existing_value == receipt_value
            && same_ref_identity(
                "runner_exchange_request_ref",
                &existing_request_ref,
                &projected.request_ref,
            )?
            && same_ref_identity(
                "runner_exchange_result_ref",
                &existing_result_ref,
                &projected.result_ref,
            )?
        {
            return Ok(persisted_harbor_trial(
                db_path,
                receipt,
                &receipt.stage_manifest_digest,
                exchange_record_id,
                &projected,
            ));
        }
        bail!(
            "census run/trial identity {:?}/{:?} conflicts with immutable content",
            receipt.crucible_run_id,
            receipt.trial_id
        );
    }
    let prevalidated =
        prevalidated.context("new Harbor projection requires prevalidated source artifacts")?;

    let mut existing = Vec::new();
    let mut statement = tx.prepare(
        "SELECT receipt_json FROM harness_census_receipts WHERE cell_run_id = ?1 ORDER BY task_id",
    )?;
    let rows = statement.query_map(params![&receipt.cell_run_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        existing.push(
            serde_json::from_str::<CanonicalTaskReceipt>(&row?)
                .context("parsing existing census cell receipt")?,
        );
    }
    drop(statement);
    if let Some(first) = existing.first() {
        if first.tool_manifest_digest != receipt.tool_manifest_digest {
            anyhow::bail!("census cell identity drift in tool_manifest_digest");
        }
        for (field, expected, actual) in [
            ("cell_id", &first.cell_id, &receipt.cell_id),
            ("cell_run_id", &first.cell_run_id, &receipt.cell_run_id),
            ("campaign_id", &first.campaign_id, &receipt.campaign_id),
            ("cell_kind", &first.cell_kind, &receipt.cell_kind),
            (
                "stage_manifest_digest",
                &first.stage_manifest_digest,
                &receipt.stage_manifest_digest,
            ),
            (
                "task_set_digest",
                &first.task_set_digest,
                &receipt.task_set_digest,
            ),
            (
                "retry_policy_digest",
                &first.retry_policy_digest,
                &receipt.retry_policy_digest,
            ),
            (
                "agent_kwargs_base_digest",
                &first.agent_kwargs_base_digest,
                &receipt.agent_kwargs_base_digest,
            ),
            (
                "agent_kwargs_digest",
                &first.agent_kwargs_digest,
                &receipt.agent_kwargs_digest,
            ),
            (
                "agent_allowed_hosts_digest",
                &first.agent_allowed_hosts_digest,
                &receipt.agent_allowed_hosts_digest,
            ),
            ("composition", &first.composition, &receipt.composition),
            (
                "composition_digest",
                &first.composition_digest,
                &receipt.composition_digest,
            ),
            (
                "profile_digest",
                &first.profile_digest,
                &receipt.profile_digest,
            ),
            ("harness", &first.harness, &receipt.harness),
            (
                "harness_version",
                &first.harness_version,
                &receipt.harness_version,
            ),
            (
                "adapter_digest",
                &first.adapter_digest,
                &receipt.adapter_digest,
            ),
            ("skill_digest", &first.skill_digest, &receipt.skill_digest),
            ("mcp_digest", &first.mcp_digest, &receipt.mcp_digest),
            ("network_mode", &first.network_mode, &receipt.network_mode),
            (
                "transport_network_mode",
                &first.transport_network_mode,
                &receipt.transport_network_mode,
            ),
            (
                "network_enforcement",
                &first.network_enforcement,
                &receipt.network_enforcement,
            ),
            (
                "task_network_enforcement",
                &first.task_network_enforcement,
                &receipt.task_network_enforcement,
            ),
            (
                "dockerfile_digest",
                &first.dockerfile_digest,
                &receipt.dockerfile_digest,
            ),
            (
                "gateway_digest",
                &first.gateway_digest,
                &receipt.gateway_digest,
            ),
            (
                "gateway_dockerfile_digest",
                &first.gateway_dockerfile_digest,
                &receipt.gateway_dockerfile_digest,
            ),
            (
                "compose_digest",
                &first.compose_digest,
                &receipt.compose_digest,
            ),
        ] {
            if expected != actual {
                anyhow::bail!("census cell identity drift in {field}");
            }
        }
        for (field, expected, actual) in [
            ("row_id", &first.row_id, &receipt.row_id),
            ("cohort_id", &first.cohort_id, &receipt.cohort_id),
            ("baseline_id", &first.baseline_id, &receipt.baseline_id),
            (
                "model_requested",
                &first.model_requested,
                &receipt.model_requested,
            ),
            (
                "provider_route_resolved",
                &first.provider_route_resolved,
                &receipt.provider_route_resolved,
            ),
            (
                "effort_requested",
                &first.effort_requested,
                &receipt.effort_requested,
            ),
            (
                "provider_effort_resolved",
                &first.provider_effort_resolved,
                &receipt.provider_effort_resolved,
            ),
            (
                "composition_requested",
                &first.composition_requested,
                &receipt.composition_requested,
            ),
            (
                "system_identity",
                &first.system_identity,
                &receipt.system_identity,
            ),
            (
                "default_resolution_source",
                &first.default_resolution_source,
                &receipt.default_resolution_source,
            ),
            (
                "effort_source",
                &first.effort_source,
                &receipt.effort_source,
            ),
        ] {
            if expected != actual {
                anyhow::bail!("census cell identity drift in {field}");
            }
        }
        if first.task_set_size != receipt.task_set_size {
            anyhow::bail!("census cell task_set_size drift");
        }
    }
    if existing.iter().any(|item| item.task_id == receipt.task_id) {
        anyhow::bail!(
            "duplicate census cell task {:?} has a different receipt identity",
            receipt.task_id
        );
    }
    let expected_size = usize::try_from(receipt.task_set_size)
        .context("census task_set_size exceeds platform limits")?;
    if existing.len() >= expected_size {
        anyhow::bail!("census cell task set is overfull");
    }
    let mut task_pairs = existing
        .iter()
        .map(|item| (item.task_id.clone(), item.comparison_task_digest.clone()))
        .collect::<Vec<_>>();
    task_pairs.push((
        receipt.task_id.clone(),
        receipt.comparison_task_digest.clone(),
    ));
    if task_pairs.len() == expected_size
        && crate::runner_exchange::canonical_task_set_digest(&task_pairs)?
            != receipt.task_set_digest
    {
        anyhow::bail!("census task_set_digest does not match comparison task identities");
    }
    let is_reliability_failure = receipt.trial_status == "reliability_failure";
    let has_reliability = is_reliability_failure
        || existing
            .iter()
            .any(|item| item.trial_status == "reliability_failure");
    let report_path = &prevalidated.report_path;
    let (run_report_path, run_report_cas_uri, evidence_cas_uri) = (
        Some(report_path.display().to_string()),
        projected.evidence_refs.first().cloned(),
        Some(projected.result_ref.clone()),
    );
    let census_run_exists = ensure_census_run_record(
        tx,
        request,
        receipt,
        CensusRunRecordInsert {
            receipt_json: &receipt_json,
            trial_json: &trial_json,
            now_ms,
            run_report_path: run_report_path.as_deref(),
            run_report_cas_uri: run_report_cas_uri.as_deref(),
            evidence_cas_uri: evidence_cas_uri.as_deref(),
            has_reliability,
        },
    )?;
    let exchange_record_id = insert_runner_exchange_record(
        tx,
        request,
        result,
        (&request_json, &result_json),
        now_ms,
        (
            receipt.composition_requested.as_deref(),
            receipt.effort_requested.as_deref(),
        ),
        Some(receipt),
    )?;
    tx.execute(
        "INSERT INTO harness_census_receipts (crucible_run_id, trial_id, campaign_id, cell_id,
         cell_run_id, task_id, task_digest, comparison_task_digest, task_set_digest, task_set_size,
         retry_policy_digest, agent_kwargs_base_digest, exchange_record_id, request_ref, result_ref,
         receipt_json, created_at_unix_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
         ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            &receipt.crucible_run_id,
            &receipt.trial_id,
            &receipt.campaign_id,
            &receipt.cell_id,
            &receipt.cell_run_id,
            &receipt.task_id,
            &receipt.task_digest,
            &receipt.comparison_task_digest,
            &receipt.task_set_digest,
            receipt.task_set_size as i64,
            &receipt.retry_policy_digest,
            &receipt.agent_kwargs_base_digest,
            exchange_record_id,
            &projected.request_ref,
            &projected.result_ref,
            &receipt_json,
            now_ms,
        ],
    )?;
    let (passed, reward, reward_breakdown, verifier_summary) = if is_reliability_failure {
        (0, 0.0, serde_json::Value::Null, None)
    } else {
        let reward = receipt
            .task_points
            .context("quality receipt is missing validated task_points")?;
        let reward_breakdown = trial
            .pointer("/verifier_result/rewards")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"reward": reward}));
        let verifier_summary = trial
            .pointer("/verifier_result/test_stdout")
            .and_then(Value::as_str)
            .map(str::to_owned);
        (
            i64::from(receipt.hard_pass == Some(true)),
            reward,
            reward_breakdown,
            verifier_summary,
        )
    };
    let reliability_failure_json = is_reliability_failure
        .then(|| {
            serde_json::to_string(&serde_json::json!({
                "class": receipt.failure_class,
                "stage": receipt.failure_stage,
                "code": receipt.failure_code,
                "detail_ref": receipt.failure_detail_ref,
            }))
        })
        .transpose()?;
    tx.execute(
        "INSERT INTO harbor_task_results (run_id, task_id, task_digest, comparison_task_digest, passed, reward,
         reward_breakdown_json, agent_name, harbor_task_ref, latency_ms, verifier_summary,
         artifacts_json, quality_eligible, reliability_failure_json, evidence_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            &receipt.cell_run_id,
            &receipt.task_id,
            &receipt.task_digest,
            &receipt.comparison_task_digest,
            passed,
            reward,
            serde_json::to_string(&reward_breakdown)?,
            &receipt.harness,
            &receipt.task_id,
            receipt.worker_wall_ms.map(|value| value as i64),
            verifier_summary,
            serde_json::to_string(&projected.evidence_refs)?,
            i64::from(!is_reliability_failure),
            reliability_failure_json,
            &trial_json,
        ],
    )?;
    let mut all_receipts = existing;
    all_receipts.push(receipt.clone());
    let complete_digest = (all_receipts.len() == expected_size)
        .then(|| {
            crate::runner_exchange::canonical_task_set_digest(
                &all_receipts
                    .iter()
                    .map(|item| (item.task_id.clone(), item.comparison_task_digest.clone()))
                    .collect::<Vec<_>>(),
            )
        })
        .transpose()?;
    if let Some(actual) = complete_digest.as_deref() {
        if actual != receipt.task_set_digest {
            anyhow::bail!("census task_set_digest mismatch");
        }
    }
    let complete = !has_reliability
        && all_receipts.len() == expected_size
        && all_receipts
            .iter()
            .all(|item| item.trial_status != "reliability_failure")
        && complete_digest.as_deref() == Some(receipt.task_set_digest.as_str());
    let cell_status = if has_reliability {
        "invalid"
    } else if complete {
        "complete"
    } else {
        "incomplete"
    };
    if census_run_exists {
        let (n, successes, point_sum): (i64, i64, f64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN passed != 0 THEN 1 ELSE 0 END), 0), COALESCE(SUM(reward), 0.0) FROM harbor_task_results WHERE run_id = ?1 AND quality_eligible != 0", 
            params![&receipt.cell_run_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)) )?;
        let successes_u64 = u64::try_from(successes).unwrap_or(0);
        let n_u64 = u64::try_from(n).unwrap_or(0);
        let point = (n_u64 > 0).then(|| point_sum / n_u64 as f64);
        let (lower, upper) = crucible_core::wilson_interval(successes_u64, n_u64, 1.96);
        tx.execute(
            "UPDATE run_records SET successes = ?1, n = ?2, point = ?3, lower = ?4, upper = ?5,
             trusted = ?6, cell_status = ?7 WHERE run_id = ?8",
            params![
                successes,
                n,
                point,
                lower,
                upper,
                i64::from(complete),
                cell_status,
                &receipt.cell_run_id
            ],
        )?;
    }
    Ok(persisted_harbor_trial(
        db_path,
        receipt,
        &prevalidated.stage_manifest_digest,
        exchange_record_id,
        &projected,
    ))
}

/// Finalize canonical Harbor data and project its compatibility rows atomically.
pub(crate) fn finalize_and_project_harbor(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
    projection: HarborTrialProjection<'_>,
) -> Result<(ledger::FinalizedAttempt, PersistedHarborTrial)> {
    let mut persisted = None;
    let finalized =
        ledger::finalize_attempt_with(db_path, registration, outcome, source_root, |tx| {
            let artifacts =
                ledger::query_artifact_references(tx, &registration.identity.attempt_id)?;
            persisted = Some(persist_harbor_trial_tx(
                tx,
                &artifacts,
                projection.request,
                projection.result,
                projection.receipt,
                projection.trial,
                projection.prevalidated,
            )?);
            Ok(())
        })?;
    Ok((
        finalized,
        persisted.context("Harbor projection produced no receipt")?,
    ))
}
fn candidate_kind_label(kind: CandidateKind) -> &'static str {
    match kind {
        CandidateKind::Model => "model",
        CandidateKind::Agent => "agent",
        CandidateKind::Deterministic => "deterministic",
    }
}

fn exchange_status_label(status: ExchangeStatus) -> &'static str {
    match status {
        ExchangeStatus::Success => "success",
        ExchangeStatus::Refused => "refused",
        ExchangeStatus::Timeout => "timeout",
        ExchangeStatus::MalformedOutput => "malformed_output",
        ExchangeStatus::ExecutionError => "execution_error",
    }
}

/// Upsert a judge's calibration measurement into the standing `judge_licences`
/// ledger, keyed by [`JudgeLicenceInsert::licence_key`] (backlog 029): a
/// judge's unlock state becomes queryable across runs — [`judge_licence_status`]
/// answers "is this judge (this model, this prompt, this rubric set)
/// currently licensed" without recomputing calibration from scratch — rather
/// than being recomputed per run and discarded. The `WHERE` guard only
/// applies an update when this measurement is at least as new as the stored
/// one, so replaying an older run's evidence cannot clobber a newer
/// measurement under the same key.
fn upsert_judge_licence(
    tx: &rusqlite::Transaction<'_>,
    licence: &JudgeLicenceInsert,
    run_id: &str,
    now_ms: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO judge_licences (
            licence_key, judge_model, unlocked, n, agreement, cohen_kappa,
            false_positive_rate, false_negative_rate, unlock_threshold,
            self_evaluation_bias_risk, generator_id, run_id,
            updated_at_unix_ms, calibration_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
        ON CONFLICT(licence_key) DO UPDATE SET
            judge_model = excluded.judge_model,
            unlocked = excluded.unlocked,
            n = excluded.n,
            agreement = excluded.agreement,
            cohen_kappa = excluded.cohen_kappa,
            false_positive_rate = excluded.false_positive_rate,
            false_negative_rate = excluded.false_negative_rate,
            unlock_threshold = excluded.unlock_threshold,
            self_evaluation_bias_risk = excluded.self_evaluation_bias_risk,
            generator_id = excluded.generator_id,
            run_id = excluded.run_id,
            updated_at_unix_ms = excluded.updated_at_unix_ms,
            calibration_json = excluded.calibration_json
        WHERE excluded.updated_at_unix_ms >= judge_licences.updated_at_unix_ms",
        params![
            licence.licence_key,
            licence.judge_model,
            licence.unlocked,
            to_i64(licence.n)?,
            licence.agreement,
            licence.cohen_kappa,
            licence.false_positive_rate,
            licence.false_negative_rate,
            licence.unlock_threshold,
            licence.self_evaluation_bias_risk,
            licence.generator_id,
            run_id,
            now_ms,
            licence.calibration_json,
        ],
    )
    .with_context(|| format!("upserting judge licence {}", licence.licence_key))?;
    Ok(())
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

/// How long a connection blocks-and-retries on `SQLITE_BUSY` before giving up,
/// rather than failing the instant a concurrent reader/writer holds the lock.
/// Every runner invocation, `crucible runs` query, and `serve` request opens
/// its own short-lived [`Connection`] against the same on-disk file (see
/// [`open_initialized`]), so concurrent access is routine, not exceptional,
/// once `serve`'s accept loop stops serializing requests.
const RUN_LEDGER_BUSY_TIMEOUT_MS: u64 = 5_000;

fn open_initialized(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating run database directory {}", parent.display()))?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening run database {}", db_path.display()))?;
    // Explicit, not relying on rusqlite's own internal default: self-documents
    // the contention-tolerance contract here and survives a future rusqlite
    // upgrade that might change (or drop) its implicit default.
    conn.busy_timeout(std::time::Duration::from_millis(RUN_LEDGER_BUSY_TIMEOUT_MS))
        .context("setting sqlite busy_timeout")?;
    init_schema(&conn)?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    validate_legacy_run_records_schema(conn)?;
    let run_records_sql = run_records_create_table_sql("run_records", true);

    conn.execute_batch(&format!(
        "
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS schema_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        INSERT OR IGNORE INTO schema_meta (key, value)
        VALUES ('schema_version', 'crucible.run_store.v1');

        CREATE TABLE IF NOT EXISTS invocations (
            invocation_id TEXT PRIMARY KEY,
            created_at_unix_ms INTEGER NOT NULL,
            output_dir TEXT NOT NULL,
            run_report_path TEXT NOT NULL,
            report_schema_version TEXT NOT NULL,
            report_json TEXT NOT NULL
        );

        {run_records_sql}

        CREATE INDEX IF NOT EXISTS idx_run_records_benchmark
            ON run_records(benchmark_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_run_records_config
            ON run_records(benchmark_id, config_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_run_records_model
            ON run_records(benchmark_id, model, created_at_unix_ms DESC);

        CREATE TABLE IF NOT EXISTS run_artifacts (
            run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (run_id, path)
        );

        CREATE TABLE IF NOT EXISTS prompt_task_results (
            run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
            task_id TEXT NOT NULL,
            task_class TEXT,
            passed INTEGER NOT NULL,
            quality_eligible INTEGER NOT NULL DEFAULT 1,
            latency_ms INTEGER,
            response_id TEXT,
            requested_model TEXT,
            response_model TEXT,
            prompt_hash TEXT,
            rubric_hash TEXT,
            pass_metric TEXT,
            pass_k INTEGER,
            tracked_results_json TEXT NOT NULL DEFAULT '[]',
            prompt_tokens INTEGER,
            completion_tokens INTEGER,
            total_tokens INTEGER,
            cost_usd REAL,
            output_text TEXT,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (run_id, task_id)
        );


        CREATE TABLE IF NOT EXISTS harbor_task_results (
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
            quality_eligible INTEGER NOT NULL DEFAULT 1,
            reliability_failure_json TEXT,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (run_id, task_id)
        );

        CREATE TABLE IF NOT EXISTS run_record_materializations (
            run_id TEXT PRIMARY KEY REFERENCES run_records(run_id) ON DELETE CASCADE,
            run_record_schema_version TEXT NOT NULL,
            run_record_json TEXT NOT NULL,
            evaluation_card_schema_version TEXT NOT NULL,
            evaluation_card_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS judge_licences (
            licence_key TEXT PRIMARY KEY,
            judge_model TEXT NOT NULL,
            unlocked INTEGER NOT NULL,
            n INTEGER NOT NULL,
            agreement REAL NOT NULL,
            cohen_kappa REAL NOT NULL,
            false_positive_rate REAL NOT NULL,
            false_negative_rate REAL NOT NULL,
            unlock_threshold REAL NOT NULL,
            self_evaluation_bias_risk INTEGER NOT NULL,
            generator_id TEXT,
            run_id TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL,
            calibration_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS runner_exchange_records (
            record_id INTEGER PRIMARY KEY AUTOINCREMENT,
            invocation_id TEXT NOT NULL,
            exchange_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            repo TEXT NOT NULL,
            git_sha TEXT NOT NULL,
            adapter_name TEXT NOT NULL,
            adapter_version TEXT NOT NULL,
            adapter_digest TEXT NOT NULL,
            candidate_kind TEXT NOT NULL,
            harness TEXT NOT NULL,
            harness_version TEXT NOT NULL,
            composition_requested TEXT,
            effort_requested TEXT,
            agent_kwargs_digest TEXT,
            agent_kwargs_base_digest TEXT,
            agent_allowed_hosts_digest TEXT,
            cell_id TEXT,
            cell_run_id TEXT,
            comparison_task_digest TEXT,
            task_set_digest TEXT,
            task_set_size INTEGER,
            retry_policy_digest TEXT,
            model_provider TEXT,
            model_name TEXT,
            status TEXT NOT NULL,
            error_code TEXT,
            retryable INTEGER,
            started_at TEXT NOT NULL,
            finished_at TEXT NOT NULL,
            request_json TEXT NOT NULL,
            result_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_invocation
            ON runner_exchange_records(invocation_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_exchange
            ON runner_exchange_records(exchange_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_task_status
            ON runner_exchange_records(task_id, status, created_at_unix_ms DESC);
        CREATE TABLE IF NOT EXISTS harness_census_receipts (
            crucible_run_id TEXT PRIMARY KEY,
            trial_id TEXT NOT NULL UNIQUE,
            campaign_id TEXT NOT NULL,
            cell_id TEXT,
            cell_run_id TEXT,
            task_id TEXT,
            task_digest TEXT,
            comparison_task_digest TEXT,
            task_set_digest TEXT,
            task_set_size INTEGER,
            retry_policy_digest TEXT,
            agent_kwargs_base_digest TEXT,
            exchange_record_id INTEGER NOT NULL REFERENCES runner_exchange_records(record_id),
            request_ref TEXT NOT NULL,
            result_ref TEXT NOT NULL,
            receipt_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_census_receipts_campaign
            ON harness_census_receipts(campaign_id, created_at_unix_ms DESC);
        CREATE TABLE IF NOT EXISTS harness_census_comparisons (
            comparison_id TEXT PRIMARY KEY,
            campaign_id TEXT NOT NULL,
            cohort_id TEXT,
            task_set_digest TEXT,
            attribution TEXT NOT NULL,
            scope TEXT NOT NULL,
            comparison_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        ",
    ))
    .context("initializing run-store schema")?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "composition_requested",
        "TEXT",
    )?;
    ensure_column(conn, "runner_exchange_records", "effort_requested", "TEXT")?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "agent_kwargs_digest",
        "TEXT",
    )?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "agent_allowed_hosts_digest",
        "TEXT",
    )?;
    ensure_column(conn, "prompt_task_results", "task_class", "TEXT")?;
    ensure_column(
        conn,
        "prompt_task_results",
        "quality_eligible",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    conn.execute(
        "UPDATE prompt_task_results
         SET quality_eligible = 0
         WHERE quality_eligible = 1
           AND json_extract(evidence_json, '$.verdict') = 'unknown'
           AND run_id IN (
               SELECT run_id FROM run_records WHERE runner_kind = 'agentic_judge'
           )",
        [],
    )
    .context("backfilling agentic UNKNOWN prompt denominator eligibility")?;
    ensure_column(conn, "prompt_task_results", "latency_ms", "INTEGER")?;
    ensure_column(conn, "prompt_task_results", "response_id", "TEXT")?;
    ensure_column(conn, "prompt_task_results", "pass_metric", "TEXT")?;
    ensure_column(conn, "prompt_task_results", "pass_k", "INTEGER")?;
    ensure_column(
        conn,
        "prompt_task_results",
        "tracked_results_json",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    ensure_column(
        conn,
        "harbor_task_results",
        "quality_eligible",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    ensure_column(
        conn,
        "harbor_task_results",
        "reliability_failure_json",
        "TEXT",
    )?;
    conn.execute(
        "UPDATE harbor_task_results
         SET quality_eligible = 0
         WHERE reliability_failure_json IS NOT NULL",
        [],
    )
    .context("backfilling Harbor reliability denominator eligibility")?;
    ensure_run_record_column(conn, "harness")?;
    ensure_run_record_column(conn, "tool_allowlist")?;
    ensure_run_record_column(conn, "trace_path")?;
    // Backlog 971: `DEFAULT 1` so every run in a ledger that predates the
    // calibration gate reads as trusted (not retroactively distrusted); new
    // rows always supply an explicit value computed from the run's own
    // evidence (see `EvidenceMetadata::trusted`), so the default only ever
    // back-fills historical rows.
    ensure_run_record_column(conn, "trusted")?;
    // Response identity is nullable. Reopening a legacy ledger normalizes
    // its empty-string sentinel to SQL NULL below.
    ensure_run_record_column(conn, "response_model")?;
    // Backlog 974: the grader/scoring identity already folded into
    // `config_id`, carried as its own column so `compare_configs` can test
    // axis equality directly instead of parsing `config_id`.
    ensure_run_record_column(conn, "scoring_id")?;
    // Backlog 974: an env-backed (`harbor_task`) run's declared
    // `ResourceEnvelope`, as raw JSON. `NULL` means undeclared or
    // not applicable; envelope presence is meaningful to comparison.
    ensure_run_record_column(conn, "resource_envelope")?;
    // Factory-fleet ff-s1: per-run git provenance, captured from the spec
    // file's containing directory at persist time. `NULL` for a built-in
    // receipt run, a spec outside any git checkout, or an older ledger that
    // predates this field; metadata only, never folded into config identity.
    ensure_run_record_column(conn, "git_sha")?;
    ensure_run_record_column(conn, "repo")?;
    for column in [
        "cell_id",
        "cell_run_id",
        "stage_manifest_digest",
        "task_set_digest",
        "comparison_task_digest",
        "task_set_size",
        "retry_policy_digest",
        "agent_kwargs_base_digest",
        "cell_status",
    ] {
        ensure_run_record_column(conn, column)?;
    }
    for (table, column, declaration) in [
        ("harness_census_receipts", "cell_id", "TEXT"),
        ("harness_census_receipts", "cell_run_id", "TEXT"),
        ("harness_census_receipts", "task_id", "TEXT"),
        ("harness_census_receipts", "task_digest", "TEXT"),
        (
            "runner_exchange_records",
            "agent_kwargs_base_digest",
            "TEXT",
        ),
        ("runner_exchange_records", "cell_id", "TEXT"),
        ("runner_exchange_records", "cell_run_id", "TEXT"),
        ("runner_exchange_records", "task_set_digest", "TEXT"),
        ("runner_exchange_records", "task_set_size", "INTEGER"),
        ("runner_exchange_records", "retry_policy_digest", "TEXT"),
        ("runner_exchange_records", "comparison_task_digest", "TEXT"),
        ("harness_census_receipts", "task_set_digest", "TEXT"),
        ("harness_census_receipts", "comparison_task_digest", "TEXT"),
        ("harness_census_receipts", "task_set_size", "INTEGER"),
        ("harness_census_receipts", "retry_policy_digest", "TEXT"),
        (
            "harness_census_receipts",
            "agent_kwargs_base_digest",
            "TEXT",
        ),
    ] {
        ensure_column(conn, table, column, declaration)?;
    }
    ensure_column(conn, "harbor_task_results", "task_digest", "TEXT")?;
    ensure_column(
        conn,
        "harbor_task_results",
        "comparison_task_digest",
        "TEXT",
    )?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_census_cell_task\n             ON harness_census_receipts(cell_run_id, task_id);\n         CREATE INDEX IF NOT EXISTS idx_census_cell_run\n             ON harness_census_receipts(cell_run_id, created_at_unix_ms DESC);\n         CREATE UNIQUE INDEX IF NOT EXISTS idx_harbor_cell_task\n             ON harbor_task_results(run_id, task_id);"
    )?;
    ensure_nullable_response_model(conn)?;
    census::ensure_census_receipts_without_run_fk(conn)?;
    ledger::init_schema(conn)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemaColumn {
    name: String,
    decl_type: String,
    not_null: i64,
    default_value: Option<String>,
    primary_key: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunRecordColumn {
    name: &'static str,
    decl_type: &'static str,
    not_null: i64,
    default_value: Option<&'static str>,
    primary_key: i64,
    references: Option<&'static str>,
}

const fn run_record_column(
    name: &'static str,
    decl_type: &'static str,
    not_null: i64,
    default_value: Option<&'static str>,
    primary_key: i64,
    references: Option<&'static str>,
) -> RunRecordColumn {
    RunRecordColumn {
        name,
        decl_type,
        not_null,
        default_value,
        primary_key,
        references,
    }
}

const RUN_RECORD_TABLE_SCHEMA: &[RunRecordColumn] = &[
    run_record_column("run_id", "TEXT", 0, None, 1, None),
    run_record_column(
        "invocation_id",
        "TEXT",
        1,
        None,
        0,
        Some("REFERENCES invocations(invocation_id) ON DELETE CASCADE"),
    ),
    run_record_column("ordinal", "INTEGER", 1, None, 0, None),
    run_record_column("benchmark_id", "TEXT", 1, None, 0, None),
    run_record_column("title", "TEXT", 1, None, 0, None),
    run_record_column("runner_kind", "TEXT", 1, None, 0, None),
    run_record_column("config_id", "TEXT", 1, None, 0, None),
    run_record_column("provider", "TEXT", 0, None, 0, None),
    run_record_column("model", "TEXT", 0, None, 0, None),
    run_record_column("created_at_unix_ms", "INTEGER", 1, None, 0, None),
    run_record_column("output_dir", "TEXT", 1, None, 0, None),
    run_record_column("run_report_path", "TEXT", 1, None, 0, None),
    run_record_column("evidence_path", "TEXT", 0, None, 0, None),
    run_record_column("spec_path", "TEXT", 0, None, 0, None),
    run_record_column("score_metric", "TEXT", 1, None, 0, None),
    run_record_column("successes", "INTEGER", 1, None, 0, None),
    run_record_column("n", "INTEGER", 1, None, 0, None),
    run_record_column("point", "REAL", 0, None, 0, None),
    run_record_column("lower", "REAL", 1, None, 0, None),
    run_record_column("upper", "REAL", 1, None, 0, None),
    run_record_column("confidence", "REAL", 1, None, 0, None),
    run_record_column("score_method", "TEXT", 1, None, 0, None),
    run_record_column("eval_json", "TEXT", 1, None, 0, None),
    run_record_column("harness", "TEXT", 0, None, 0, None),
    run_record_column("tool_allowlist", "TEXT", 0, None, 0, None),
    run_record_column("trace_path", "TEXT", 0, None, 0, None),
    run_record_column("trusted", "INTEGER", 1, Some("1"), 0, None),
    run_record_column("response_model", "TEXT", 0, None, 0, None),
    run_record_column("scoring_id", "TEXT", 1, Some("''"), 0, None),
    run_record_column("resource_envelope", "TEXT", 0, None, 0, None),
    run_record_column("git_sha", "TEXT", 0, None, 0, None),
    run_record_column("repo", "TEXT", 0, None, 0, None),
    run_record_column("cell_id", "TEXT", 0, None, 0, None),
    run_record_column("cell_run_id", "TEXT", 0, None, 0, None),
    run_record_column("stage_manifest_digest", "TEXT", 0, None, 0, None),
    run_record_column("task_set_digest", "TEXT", 0, None, 0, None),
    run_record_column("comparison_task_digest", "TEXT", 0, None, 0, None),
    run_record_column("task_set_size", "INTEGER", 0, None, 0, None),
    run_record_column("retry_policy_digest", "TEXT", 0, None, 0, None),
    run_record_column("agent_kwargs_base_digest", "TEXT", 0, None, 0, None),
    run_record_column("cell_status", "TEXT", 0, None, 0, None),
];

fn run_record_column_sql(column: &RunRecordColumn, include_name: bool) -> String {
    let mut declaration = if include_name {
        format!("{} {}", column.name, column.decl_type)
    } else {
        column.decl_type.to_string()
    };
    if column.primary_key != 0 {
        declaration.push_str(" PRIMARY KEY");
    }
    if column.not_null != 0 {
        declaration.push_str(" NOT NULL");
    }
    if let Some(default_value) = column.default_value {
        declaration.push_str(" DEFAULT ");
        declaration.push_str(default_value);
    }
    if let Some(references) = column.references {
        declaration.push(' ');
        declaration.push_str(references);
    }
    declaration
}

fn run_records_create_table_sql(table: &str, if_not_exists: bool) -> String {
    let create_clause = if if_not_exists { "IF NOT EXISTS " } else { "" };
    let columns = RUN_RECORD_TABLE_SCHEMA
        .iter()
        .map(|column| run_record_column_sql(column, true))
        .collect::<Vec<_>>()
        .join(",\n    ");
    format!("CREATE TABLE {create_clause}{table} (\n    {columns}\n);")
}

fn read_schema_columns(conn: &Connection, table: &str) -> Result<Vec<SchemaColumn>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("preparing {table} schema inspection"))?;
    let rows = statement.query_map([], |row| {
        Ok(SchemaColumn {
            name: row.get(1)?,
            decl_type: row.get(2)?,
            not_null: row.get(3)?,
            default_value: row.get(4)?,
            primary_key: row.get(5)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("reading {table} schema"))
}

fn expected_run_record_column(name: &str) -> Option<&'static RunRecordColumn> {
    RUN_RECORD_TABLE_SCHEMA
        .iter()
        .find(|expected| expected.name == name)
}
fn ensure_run_record_column(conn: &Connection, column: &str) -> Result<()> {
    let expected = expected_run_record_column(column)
        .with_context(|| format!("unknown run_records column {column:?}"))?;
    let declaration = run_record_column_sql(expected, false);
    ensure_column(conn, "run_records", column, &declaration)
}

fn validate_run_record_schema(columns: &[SchemaColumn], allow_missing: bool) -> Result<()> {
    for column in columns {
        let Some(expected) = expected_run_record_column(&column.name) else {
            anyhow::bail!(
                "run_records response_model migration refused: unrecognized column {:?}",
                column.name
            );
        };
        let matches_canonical = column.decl_type.eq_ignore_ascii_case(expected.decl_type)
            && column.not_null == expected.not_null
            && column.default_value.as_deref() == expected.default_value
            && column.primary_key == expected.primary_key;
        let matches_historical_response_model = column.name == "response_model"
            && column.decl_type.eq_ignore_ascii_case("TEXT")
            && column.not_null == 1
            && matches!(column.default_value.as_deref(), None | Some("''"))
            && column.primary_key == 0;
        if !matches_canonical && !matches_historical_response_model {
            anyhow::bail!(
                "run_records response_model migration refused: unsupported schema for {:?}",
                column.name
            );
        }
    }
    if !allow_missing {
        for expected in RUN_RECORD_TABLE_SCHEMA {
            if !columns.iter().any(|column| column.name == expected.name) {
                anyhow::bail!(
                    "run_records response_model migration refused: missing column {:?}",
                    expected.name
                );
            }
        }
    }
    Ok(())
}

/// Reject an untrusted legacy shape before additive `ALTER TABLE` operations
/// can mutate it. Missing known columns remain valid additive migrations.
fn validate_legacy_run_records_schema(conn: &Connection) -> Result<()> {
    let columns = read_schema_columns(conn, "run_records")?;
    validate_run_record_schema(&columns, true)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl_type: &str) -> Result<()> {
    let columns = read_schema_columns(conn, table)?;
    if !columns.iter().any(|existing| existing.name == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl_type}"),
            [],
        )
        .with_context(|| format!("adding {table}.{column} column"))?;
    }
    Ok(())
}

fn ensure_nullable_response_model(conn: &Connection) -> Result<()> {
    let columns = read_schema_columns(conn, "run_records")?;
    validate_run_record_schema(&columns, false)?;
    let response_model_not_null = columns
        .iter()
        .find(|column| column.name == "response_model")
        .map(|column| column.not_null);
    if response_model_not_null != Some(1) {
        conn.execute(
            "UPDATE run_records SET response_model = NULL WHERE response_model = ''",
            [],
        )
        .context("normalizing empty response models")?;
        return Ok(());
    }

    let index_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = 'run_records' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let trigger_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'trigger' AND tbl_name = 'run_records' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    let legacy_alter_table: i64 =
        conn.query_row("PRAGMA legacy_alter_table", [], |row| row.get(0))?;
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    }
    conn.execute_batch("PRAGMA legacy_alter_table = ON")?;
    let migration = (|| -> Result<()> {
        let run_records_sql = run_records_create_table_sql("run_records", false);
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             ALTER TABLE run_records RENAME TO run_records_response_model_old;
             {run_records_sql}
             INSERT INTO run_records (
                 run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                 config_id, provider, model, created_at_unix_ms, output_dir,
                 run_report_path, evidence_path, spec_path, score_metric, successes,
                 n, point, lower, upper, confidence, score_method, eval_json,
                 harness, tool_allowlist, trace_path, trusted, response_model,
                 scoring_id, resource_envelope, git_sha, repo
             ) SELECT
                 run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                 config_id, provider, model, created_at_unix_ms, output_dir,
                 run_report_path, evidence_path, spec_path, score_metric, successes,
                 n, point, lower, upper, confidence, score_method, eval_json,
                 harness, tool_allowlist, trace_path, trusted, response_model,
                 scoring_id, resource_envelope, git_sha, repo
             FROM run_records_response_model_old;
             DROP TABLE run_records_response_model_old;
             UPDATE run_records SET response_model = NULL WHERE response_model = '';"
        ))?;
        for sql in index_sql.iter().chain(trigger_sql.iter()) {
            conn.execute_batch(sql)?;
        }
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if migration.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.execute_batch(&format!("PRAGMA legacy_alter_table = {legacy_alter_table}"))?;
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
    }
    migration
}

struct MaterializedRecord {
    run_record: Value,
    evaluation_card: Value,
}

struct MaterializeInput<'a> {
    eval: &'a EvalReport,
    metadata: &'a EvidenceMetadata,
    run_id: &'a str,
    runner_kind: &'a str,
    config_id: &'a str,
    now_ms: i64,
    output_dir: &'a str,
    run_report_path: &'a str,
}

fn materialize_run_record(input: &MaterializeInput<'_>) -> Result<(RunRecord, EvaluationCard)> {
    let timestamp = format_rfc3339_ms(input.now_ms)?;
    let evaluation_card = EvaluationCard {
        schema_version: EVALUATION_CARD_SCHEMA.to_string(),
        provenance: Provenance {
            model: provenance_model(input.metadata),
            model_version: provenance_model_version(input.metadata).unwrap_or_default(),
            seed_count: 1,
            temperature: provenance_temperature(input.metadata),
            prompt_hash: combined_hash(
                input
                    .metadata
                    .prompt_tasks
                    .iter()
                    .filter_map(|task| task.prompt_hash.as_deref())
                    .collect(),
            ),
            rubric_hash: combined_hash(
                input
                    .metadata
                    .prompt_tasks
                    .iter()
                    .filter_map(|task| task.rubric_hash.as_deref())
                    .collect(),
            ),
            fixture_refs: declared_fixture_refs(input.metadata.spec_path.as_deref())?,
        },
        cost_usd: input
            .metadata
            .prompt_tasks
            .iter()
            .filter_map(|task| task.cost_usd)
            .sum(),
        timestamp,
    };

    let run_record = RunRecord {
        schema_version: RUN_RECORD_SCHEMA.to_string(),
        run_id: input.run_id.to_string(),
        benchmark_id: input.eval.id.clone(),
        config_id: input.config_id.to_string(),
        runner_kind: input.runner_kind.to_string(),
        output_dir: input.output_dir.to_string(),
        run_report: input.run_report_path.to_string(),
        evidence_path: input.metadata.evidence_path.clone(),
        spec_path: input.metadata.spec_path.clone(),
        trace_path: input.metadata.trace_path.clone(),
        artifacts: input.eval.artifacts.clone(),
        score: RunScore {
            metric: input.eval.score.metric.to_string(),
            successes: input.eval.score.successes,
            n: input.eval.score.n,
            point: input.eval.score.point,
            lower: input.eval.score.lower,
            upper: input.eval.score.upper,
            confidence: input.eval.score.confidence,
            method: input.eval.score.method.to_string(),
        },
        evaluation_card: evaluation_card.clone(),
    };
    Ok((run_record, evaluation_card))
}

fn normalized_definition(
    eval: &EvalReport,
    report_schema_version: &str,
    metadata: &EvidenceMetadata,
    source_repo: Option<&str>,
    source_revision: Option<&str>,
) -> NormalizedDefinition {
    let spec = metadata
        .spec_path
        .as_deref()
        .and_then(|path| read_json_artifact(Path::new(path)).ok());
    let schema_version = spec
        .as_ref()
        .and_then(|value| value.get("schema_version"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some(report_schema_version.to_string()));
    NormalizedDefinition {
        eval_id: eval.id.clone(),
        schema_version,
        definition: serde_json::json!({
            "eval_id": eval.id,
            "title": eval.title,
            "report_schema_version": report_schema_version,
            "spec": spec,
        }),
        source_repo: source_repo.map(str::to_string),
        source_revision: source_revision.map(str::to_string),
    }
}

fn normalized_treatment(
    metadata: &EvidenceMetadata,
    runner_kind: &str,
    config_id: &str,
) -> RequestedTreatment {
    let model_name = metadata.model.clone().or_else(|| {
        metadata
            .prompt_tasks
            .first()
            .and_then(|task| task.requested_model.clone())
    });
    let requested = serde_json::json!({
        "runner_kind": runner_kind,
        "config_id": config_id,
        "model_provider": metadata.provider,
        "model_name": model_name,
        "harness_name": metadata.harness,
        "harness_version": metadata.harbor_version,
        "reasoning_effort": metadata.harbor_reasoning_effort,
        "composition": metadata.harbor_composition,
        "temperature": metadata.temperature,
        "max_output_units": metadata.max_output_units,
        "tool_allowlist": metadata
            .tool_allowlist
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok()),
        "resource_envelope": metadata
            .resource_envelope
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok()),
    });
    RequestedTreatment {
        model_provider: metadata.provider.clone(),
        model_name,
        reasoning_effort: metadata.harbor_reasoning_effort.clone(),
        harness_name: metadata.harness.clone(),
        harness_version: metadata.harbor_version.clone(),
        composition: metadata.harbor_composition.clone(),
        requested,
    }
}

fn normalized_reliability_failure(metadata: &EvidenceMetadata) -> Option<(String, String, bool)> {
    if let Some(failure) = metadata.reliability_failure.as_ref() {
        return Some((
            failure.class.clone(),
            failure.code.clone(),
            failure.retryable,
        ));
    }
    metadata
        .harbor_tasks
        .iter()
        .find(|task| !task.quality_eligible)
        .map(|task| {
            let value = task
                .reliability_failure_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let code = value
                .as_ref()
                .and_then(|value| value.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("reliability_failure");
            let policy = crucible_core::harbor_reliability_policy(code);
            (
                value
                    .as_ref()
                    .and_then(|value| value.get("class"))
                    .and_then(Value::as_str)
                    .or_else(|| policy.map(|policy| policy.class))
                    .unwrap_or("reliability")
                    .to_string(),
                code.to_string(),
                value
                    .as_ref()
                    .and_then(|value| value.get("retryable"))
                    .and_then(Value::as_bool)
                    .or_else(|| policy.map(|policy| policy.retryable))
                    .unwrap_or(false),
            )
        })
}

fn sum_optional_u64(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    let mut total = None;
    for value in values.flatten() {
        total = Some(total.unwrap_or(0u64).saturating_add(value));
    }
    total
}

fn sum_optional_f64(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut total = None;
    for value in values.flatten() {
        total = Some(total.unwrap_or(0.0) + value);
    }
    total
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
    let (failure_class, failure_code, retryable) = reliability
        .clone()
        .map(|(class, code, retryable)| (Some(class), Some(code), Some(retryable)))
        .unwrap_or((None, None, None));
    let outcome = if has_reliability || !has_score {
        "unknown"
    } else if eval.score.successes == eval.score.n {
        "pass"
    } else {
        "fail"
    };
    let status = reliability
        .as_ref()
        .map(|(class, code, retryable)| {
            if crucible_core::harbor_reliability_is_runtime(class, code, *retryable) {
                "failed"
            } else {
                "invalid"
            }
        })
        .unwrap_or("completed");
    TerminalOutcome {
        status: status.to_string(),
        outcome: outcome.to_string(),
        quality_eligible,
        failure_class,
        failure_code,
        retryable,
        observed_model_provider,
        observed_model_name,
        observed_reasoning_effort,
        observed_harness_name,
        observed_harness_version,
        observed_composition,
        judge_calibration_status,
        score: if has_reliability || !has_score {
            ScoreFields::default()
        } else {
            ScoreFields {
                metric: Some(eval.score.metric.to_string()),
                successes: Some(eval.score.successes),
                sample_size: Some(eval.score.n),
                point: eval.score.point,
                lower: Some(eval.score.lower),
                upper: Some(eval.score.upper),
                confidence: Some(eval.score.confidence),
                interval_method: Some(eval.score.method.to_string()),
            }
        },
        usage,
        decision,
        ..TerminalOutcome::default()
    }
}

/// Normalize an explicit legacy report import into the same typed classifier
/// ordinary execution uses directly.
fn normalized_terminal_outcome(eval: &EvalReport, metadata: &EvidenceMetadata) -> TerminalOutcome {
    let reliability = normalized_reliability_failure(metadata);
    let observed_model_name = match metadata.runner_kind.as_deref() {
        Some("prompt_benchmark") | Some("agentic_judge") => provenance_model_version(metadata),
        _ => metadata.model.clone(),
    };
    let judge_calibration_status =
        (metadata.runner_kind.as_deref() == Some("agentic_judge")).then(|| {
            match metadata.judge_licence.as_ref() {
                Some(licence) if licence.unlocked => "unlocked",
                Some(_) => "locked",
                None => "missing",
            }
            .to_string()
        });
    let decision = metadata
        .spec_path
        .as_ref()
        .and_then(|path| read_json_artifact(Path::new(path)).ok())
        .and_then(|spec| {
            spec.get("decision")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let input_total = sum_optional_u64(metadata.prompt_tasks.iter().map(|task| task.input_units));
    let output_total = sum_optional_u64(metadata.prompt_tasks.iter().map(|task| task.output_units));
    ordinary_terminal_outcome(OrdinaryTerminalInput {
        eval,
        reliability,
        allowed_for_quality: metadata.trusted,
        observed_model_provider: metadata.provider.clone(),
        observed_model_name,
        observed_reasoning_effort: metadata.harbor_reasoning_effort.clone(),
        observed_harness_name: metadata.harness.clone(),
        observed_harness_version: metadata.harbor_version.clone(),
        observed_composition: metadata.harbor_composition.clone(),
        judge_calibration_status,
        usage: UsageFields {
            input_tokens: input_total,
            output_tokens: output_total,
            cost_usd: sum_optional_f64(metadata.prompt_tasks.iter().map(|task| task.cost_usd)),
            latency_ms: sum_optional_u64(
                metadata
                    .prompt_tasks
                    .iter()
                    .map(|task| task.latency_ms)
                    .chain(metadata.harbor_tasks.iter().map(|task| task.latency_ms)),
            ),
            ..UsageFields::default()
        },
        decision,
    })
}

fn extract_metadata(eval: &EvalReport) -> Result<EvidenceMetadata> {
    let mut metadata = EvidenceMetadata::default();
    for artifact in &eval.artifacts {
        if artifact.ends_with(".json") {
            let path = Path::new(artifact);
            let value = read_json_artifact(path)?;
            if value["schema_version"] == "crucible.prompt_run_evidence.v1" {
                merge_prompt_metadata(&mut metadata, artifact, &value, "prompt")?;
            } else if value["schema_version"] == "crucible.agentic_judge_evidence.v1" {
                merge_prompt_metadata(&mut metadata, artifact, &value, "judge")?;
            } else if value["schema_version"] == "crucible.spec_run_evidence.v1" {
                merge_spec_metadata(&mut metadata, artifact, &value)?;
            } else if value["schema_version"] == "crucible.harbor_run_evidence.v1" {
                merge_harbor_metadata(&mut metadata, artifact, &value);
            } else if value["schema_version"] == TRACE_SCHEMA {
                metadata.trace_path = Some(artifact.to_string());
            }
        }
    }
    Ok(metadata)
}

/// Shared metadata/task extraction for prompt-shaped evidence: the built-in
/// prompt benchmark runner (`config_prefix = "prompt"`) and the agentic judge
/// runner (`config_prefix = "judge"`, backlog 012). Both write the identical
/// `{runner, provider, model, temperature, system_prompt_hash, tasks[...]}`
/// shape; the prefix only keeps their `config_id` namespaces from colliding
/// when both target the same provider/model.
fn merge_prompt_metadata(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
    config_prefix: &str,
) -> Result<()> {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.provider = value
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.provider.take());
    metadata.model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.model.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.temperature = value
        .get("temperature")
        .and_then(Value::as_f64)
        .or(metadata.temperature.take());
    metadata.max_output_units = value
        .get("max_output_units")
        .and_then(Value::as_u64)
        .or(metadata.max_output_units.take());
    metadata.harness = value
        .get("harness")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.harness.take());
    metadata.tool_allowlist = value
        .get("tool_allowlist")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
        .map(|tools| serde_json::to_string(tools).unwrap_or_default())
        .or(metadata.tool_allowlist.take());
    metadata.evidence_path = Some(artifact.to_string());

    if config_prefix == "judge" {
        metadata.judge_licence = judge_licence_from_evidence(value);
        // Backlog 971: the calibration gate is structural, not a note string.
        // `None` (no calibration measured at all) is untrusted, the same
        // "locked/unlicensed until measured" default `judge_licence_key`
        // uses — an unmeasured judge is diagnostic, not licensed.
        metadata.trusted = metadata
            .judge_licence
            .as_ref()
            .is_some_and(|licence| licence.unlocked);
    }

    let provider = metadata.provider.as_deref().unwrap_or("provider");
    let model = metadata.model.as_deref().unwrap_or("model");
    let temperature = metadata
        .temperature
        .map(|value| value.to_string())
        .unwrap_or_else(|| "default".to_string());
    let max_output_units = metadata
        .max_output_units
        .map(|value| value.to_string())
        .unwrap_or_else(|| "default".to_string());
    let system_prompt_hash = value
        .get("system_prompt_hash")
        .and_then(Value::as_str)
        .unwrap_or("prompt");

    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .with_context(|| format!("{artifact} is prompt evidence without a tasks array"))?;

    // Backlog 973: fold grader/scoring-method identity into config identity
    // when evidence carries rubric hashes. Legacy evidence without that field
    // keeps its historical config-id shape.
    let mut rubric_hashes: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.get("rubric_hash").and_then(Value::as_str))
        .collect();
    rubric_hashes.sort_unstable();
    let scoring_id = if rubric_hashes.is_empty() {
        String::new()
    } else {
        stable_hash_bytes(rubric_hashes.iter().map(|hash| hash.as_bytes()))
    };
    metadata.scoring_id = scoring_id.clone();

    let mut config_id = format!(
        "{config_prefix}:{provider}:{model}:temp={temperature}:max={max_output_units}:prompt={system_prompt_hash}"
    );
    if !scoring_id.is_empty() {
        config_id.push_str(&format!(":scoring={scoring_id}"));
    }
    // Additive suffixes only — harness/tool metadata remains opt-in, and
    // evidence without a rubric hash retains its pre-scoring identity.
    if let Some(harness) = &metadata.harness {
        config_id.push_str(&format!(":harness={harness}"));
    }
    if let Some(tool_allowlist) = &metadata.tool_allowlist {
        config_id.push_str(&format!(":tools={tool_allowlist}"));
    }
    metadata.config_id = Some(config_id);
    for task in tasks {
        let task_id = task
            .get("task_id")
            .and_then(Value::as_str)
            .with_context(|| format!("{artifact} prompt task is missing task_id"))?;
        let passed = task
            .get("passed")
            .and_then(Value::as_bool)
            .with_context(|| format!("{artifact} prompt task {task_id:?} is missing passed"))?;
        let quality_eligible = value
            .get("quality_eligible")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && task
                .get("quality_eligible")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            && !(config_prefix == "judge"
                && task.get("verdict").and_then(Value::as_str) == Some("unknown"));
        let tracked_results_json = match task.get("tracked_results") {
            None => "[]".to_string(),
            Some(value) if value.is_array() => {
                serde_json::to_string(value).context("serializing prompt tracked results")?
            }
            Some(_) => {
                anyhow::bail!("{artifact} prompt task {task_id:?} tracked_results is not an array")
            }
        };
        metadata.prompt_tasks.push(PromptTaskInsert {
            task_id: task_id.to_string(),
            class: opt_string(task.get("class")),
            pass_metric: None,
            pass_k: None,
            passed,
            quality_eligible,
            latency_ms: opt_u64(task.get("latency_ms")),
            response_id: opt_string(task.get("response_id")),
            requested_model: opt_string(task.get("requested_model")),
            response_model: opt_string(task.get("response_model")),
            prompt_hash: opt_string(task.get("prompt_hash")),
            rubric_hash: opt_string(task.get("rubric_hash")),
            tracked_results_json,
            input_units: opt_u64(task.get("prompt_tokens")),
            output_units: opt_u64(task.get("completion_tokens")),
            total_units: opt_u64(task.get("total_tokens")),
            cost_usd: task.get("cost_usd").and_then(Value::as_f64),
            output_text: opt_string(task.get("output")),
            evidence_json: serde_json::to_string(task).context("serializing prompt task row")?,
        });
    }
    Ok(())
}

/// Extract a [`JudgeLicenceInsert`] from an agentic-judge evidence JSON's
/// `calibration` object, when present and non-null. Reads the fields
/// verbatim from the evidence's already-computed `CalibrationRecord` — this
/// does not recompute agreement, κ, or the licence key, it only shapes them
/// for the `judge_licences` upsert.
fn judge_licence_from_evidence(value: &Value) -> Option<JudgeLicenceInsert> {
    let calibration = value.get("calibration")?;
    if calibration.is_null() {
        return None;
    }
    let licence_key = calibration.get("licence_key")?.as_str()?.to_string();
    if licence_key.is_empty() {
        // A calibration record predating the licence_key field (or one built
        // outside this run's licence-key computation) has nothing stable to
        // key a standing licence on — skip rather than collide every
        // key-less record onto one empty-string row.
        return None;
    }
    Some(JudgeLicenceInsert {
        licence_key,
        judge_model: calibration
            .get("judge_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        unlocked: calibration
            .get("unlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        n: calibration.get("n").and_then(Value::as_u64).unwrap_or(0),
        agreement: calibration
            .get("agreement")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        cohen_kappa: calibration
            .get("cohen_kappa")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        false_positive_rate: calibration
            .get("false_positive_rate")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        false_negative_rate: calibration
            .get("false_negative_rate")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        unlock_threshold: calibration
            .get("unlock_threshold")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        self_evaluation_bias_risk: calibration
            .get("self_evaluation_bias_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        generator_id: opt_string(calibration.get("generator_id")),
        calibration_json: calibration.to_string(),
    })
}

fn merge_spec_metadata(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
) -> Result<()> {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.evidence_path = Some(artifact.to_string());
    if let Some(signal) = value.get("reliability_failure") {
        metadata.reliability_failure = if signal.is_null() {
            None
        } else {
            Some(
                serde_json::from_value(signal.clone())
                    .with_context(|| format!("{artifact} reliability_failure is malformed"))?,
            )
        };
    }

    let is_key_recall = metadata.runner_kind.as_deref() == Some("key_recall");
    let has_pass_k = value.get("pass_k").is_some_and(|pass_k| !pass_k.is_null());
    if has_pass_k {
        let prior_task_count = metadata.prompt_tasks.len();
        metadata.config_id = Some(merge_pass_k_task_rows(metadata, artifact, value)?);
        if is_key_recall {
            metadata.prompt_tasks.truncate(prior_task_count);
        }
    } else if metadata.config_id.is_none() {
        metadata.config_id = value
            .get("corpus")
            .and_then(|corpus| corpus.get("candidate_id"))
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    Ok(())
}

fn required_nonempty_str<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a str> {
    let value = value
        .and_then(Value::as_str)
        .with_context(|| format!("missing required {field}"))?;
    if value.trim().is_empty() {
        anyhow::bail!("required {field} is empty");
    }
    Ok(value)
}

fn pass_k_config_id(
    arena_id: &str,
    arena_version: &str,
    composition_hash: &str,
    candidate_id: &str,
) -> Result<String> {
    let identity_json =
        serde_json::to_vec(&(arena_id, arena_version, composition_hash, candidate_id))
            .context("serializing pass^k execution identity")?;
    Ok(format!(
        "{candidate_id}:execution={}",
        stable_hash_bytes([identity_json.as_slice()])
    ))
}

/// Reduce validated per-trial pass^k evidence to one comparable row per task.
fn merge_pass_k_task_rows(
    metadata: &mut EvidenceMetadata,
    artifact: &str,
    value: &Value,
) -> Result<String> {
    let pass_k = value
        .get("pass_k")
        .and_then(Value::as_object)
        .with_context(|| format!("{artifact} pass_k is not an object"))?;
    let metric = required_nonempty_str(
        pass_k.get("score").and_then(|score| score.get("metric")),
        "pass_k.score.metric",
    )?;
    let k = pass_k
        .get("k")
        .and_then(Value::as_u64)
        .with_context(|| format!("{artifact} is missing numeric pass_k.k"))?;
    if k < 2 {
        anyhow::bail!("{artifact} has invalid pass_k.k={k}; k must be at least 2");
    }
    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .with_context(|| format!("{artifact} pass^k evidence is missing tasks"))?;
    if tasks.is_empty() {
        anyhow::bail!("{artifact} pass^k evidence has no tasks");
    }

    let mut by_task: BTreeMap<&str, (BTreeSet<u64>, bool)> = BTreeMap::new();
    let mut execution_identity: Option<(&str, &str, &str, &str)> = None;
    for task in tasks {
        let task_id = required_nonempty_str(task.get("task_id"), "tasks[].task_id")?;
        let trial = task
            .get("trial")
            .and_then(Value::as_u64)
            .with_context(|| format!("{artifact} task {task_id:?} is missing numeric trial"))?;
        let missed = task
            .get("missed")
            .and_then(Value::as_u64)
            .with_context(|| format!("{artifact} task {task_id:?} is missing numeric missed"))?;
        let false_positives = task
            .get("false_positives")
            .and_then(Value::as_u64)
            .with_context(|| {
                format!("{artifact} task {task_id:?} is missing numeric false_positives")
            })?;
        let identity = (
            required_nonempty_str(task.get("arena_id"), "tasks[].arena_id")?,
            required_nonempty_str(task.get("arena_version"), "tasks[].arena_version")?,
            required_nonempty_str(task.get("composition_hash"), "tasks[].composition_hash")?,
            required_nonempty_str(task.get("candidate_id"), "tasks[].candidate_id")?,
        );
        match execution_identity {
            None => execution_identity = Some(identity),
            Some(expected) if expected != identity => {
                anyhow::bail!(
                    "{artifact} pass^k tasks contain mixed arena/candidate execution identities"
                );
            }
            _ => {}
        }
        let dropped = task
            .get("dropped_invalid")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let trial_passed = task.get("error").is_none_or(Value::is_null)
            && task.get("scorer_error").is_none_or(Value::is_null)
            && dropped == 0
            && missed == 0
            && false_positives == 0;
        let entry = by_task
            .entry(task_id)
            .or_insert_with(|| (BTreeSet::new(), true));
        if !entry.0.insert(trial) {
            anyhow::bail!("{artifact} task {task_id:?} has duplicate trial id {trial}");
        }
        entry.1 &= trial_passed;
    }

    let mut expected_trials: Option<&BTreeSet<u64>> = None;
    for (task_id, (trials, _)) in &by_task {
        if trials.len() as u64 != k {
            anyhow::bail!(
                "{artifact} task {task_id:?} has {} distinct trials but pass_k.k is {k}",
                trials.len()
            );
        }
        match expected_trials {
            None => expected_trials = Some(trials),
            Some(expected) if expected != trials => {
                anyhow::bail!("{artifact} pass^k tasks have mismatched trial id sets");
            }
            _ => {}
        }
    }

    let (arena_id, arena_version, composition_hash, candidate_id) =
        execution_identity.context("pass^k evidence has no execution identity")?;
    let corpus = value.get("corpus");
    for (field, expected) in [
        ("arena_id", arena_id),
        ("arena_version", arena_version),
        ("composition_hash", composition_hash),
        ("candidate_id", candidate_id),
    ] {
        if let Some(actual) = corpus
            .and_then(|corpus| corpus.get(field))
            .and_then(Value::as_str)
        {
            if actual != expected {
                anyhow::bail!(
                    "{artifact} corpus.{field} does not match the scored task execution identity"
                );
            }
        }
    }

    for (task_id, (_, passed)) in by_task {
        metadata.prompt_tasks.push(PromptTaskInsert {
            task_id: task_id.to_string(),
            class: None,
            pass_metric: Some(metric.to_string()),
            pass_k: Some(k),
            passed,
            quality_eligible: true,
            latency_ms: None,
            response_id: None,
            requested_model: None,
            response_model: None,
            prompt_hash: None,
            rubric_hash: None,
            tracked_results_json: "[]".to_string(),
            input_units: None,
            output_units: None,
            total_units: None,
            cost_usd: None,
            output_text: None,
            evidence_json: serde_json::json!({
                "task_id": task_id,
                "metric": metric,
                "k": k,
                "pass_k_all_trials_matched": passed,
            })
            .to_string(),
        });
    }
    pass_k_config_id(arena_id, arena_version, composition_hash, candidate_id)
}

/// Extract config/harness/task-row metadata from a `harbor_task` runner's
/// `crucible.harbor_run_evidence.v1` artifact (backlog/Powder crucible-034).
/// Harbor's `--agent` selection *is* the harness identity concept
/// [`EvidenceMetadata::harness`] already tracks for prompt/judge runs (a real
/// coding agent executing inside the container, not just a model call), so it
/// is recorded there rather than left unset. Best-effort like
/// [`merge_spec_metadata`]: a task row missing an expected field is skipped
/// rather than failing the whole run's persistence.
fn merge_harbor_metadata(metadata: &mut EvidenceMetadata, artifact: &str, value: &Value) {
    metadata.runner_kind = value
        .get("runner")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.runner_kind.take());
    metadata.model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.model.take());
    metadata.spec_path = value
        .get("spec")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(metadata.spec_path.take());
    metadata.evidence_path = Some(artifact.to_string());

    let agent = value
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("agent")
        .to_string();
    metadata.harness = Some(agent.clone());
    let model = metadata.model.as_deref().unwrap_or("default");
    let agent_kwargs = value.get("agent_kwargs");
    metadata.harbor_version = value
        .get("harbor_version")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_composition = value
        .get("composition")
        .and_then(Value::as_str)
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("composition"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_reasoning_effort = value
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("reasoning_effort"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            agent_kwargs
                .and_then(|value| value.get("thinking"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_network_authority = value
        .get("network_authority")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    metadata.harbor_agent_kwargs_digest = value
        .get("agent_kwargs_digest")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| canonical_agent_kwargs_digest(agent_kwargs).ok());
    metadata.harbor_agent_allowed_hosts_digest = value
        .get("agent_allowed_hosts_digest")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .or_else(|| canonical_agent_allowed_hosts_digest(value.get("agent_allowed_hosts")).ok());
    let mut identity = BTreeMap::new();
    for (key, value) in [
        ("harbor_version", metadata.harbor_version.as_deref()),
        ("composition", metadata.harbor_composition.as_deref()),
        (
            "reasoning_effort",
            metadata.harbor_reasoning_effort.as_deref(),
        ),
        (
            "network_authority",
            metadata.harbor_network_authority.as_deref(),
        ),
        (
            "agent_kwargs_digest",
            metadata.harbor_agent_kwargs_digest.as_deref(),
        ),
        (
            "agent_allowed_hosts_digest",
            metadata.harbor_agent_allowed_hosts_digest.as_deref(),
        ),
    ] {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            identity.insert(key, value.to_string());
        }
    }
    let config_id = format!(
        "harbor:{agent}:{model}:json={}",
        serde_json::to_string(&identity).expect("Harbor metadata identity is serializable")
    );
    metadata.config_id = Some(config_id);
    // Backlog 974: this env-backed run's declared resource envelope, when
    // its corpus author configured one — persisted verbatim so
    // `compare_configs` can flag a mismatch, or an uncontrolled comparison.
    metadata.resource_envelope = value
        .get("resource_envelope")
        .filter(|envelope| !envelope.is_null())
        .map(Value::to_string);

    let Some(tasks) = value.get("tasks").and_then(Value::as_array) else {
        return;
    };
    for task in tasks {
        let Some(task_id) = task.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let passed = task.get("passed").and_then(Value::as_bool);
        let reward = task.get("reward").and_then(Value::as_f64);
        let declared_quality_eligible = task
            .get("quality_eligible")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let reliability_failure = task
            .get("reliability_failure")
            .filter(|value| !value.is_null())
            .cloned();
        let quality_eligible = declared_quality_eligible
            && passed.is_some()
            && reward.is_some()
            && reliability_failure.is_none();
        let reliability_failure_json = reliability_failure
            .or_else(|| {
                (!quality_eligible).then(|| {
                    serde_json::json!({
                        "code": "harbor_outcome_missing",
                        "retryable": false
                    })
                })
            })
            .map(|value| value.to_string());
        let reward_breakdown_json = task
            .get("reward_breakdown")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string();
        let agent_name = task
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or(&agent)
            .to_string();
        let harbor_task_ref = task
            .get("harbor_task_ref")
            .and_then(Value::as_str)
            .unwrap_or(task_id)
            .to_string();
        let latency_ms = task.get("latency_ms").and_then(Value::as_u64);
        let verifier_summary = task
            .get("verifier_summary")
            .and_then(Value::as_str)
            .map(str::to_string);
        let artifacts_json = task
            .get("artifacts")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()))
            .to_string();
        metadata.harbor_tasks.push(HarborTaskInsert {
            task_id: task_id.to_string(),
            comparison_task_digest: task
                .get("comparison_task_digest")
                .and_then(Value::as_str)
                .map(str::to_string),
            quality_eligible,
            passed: passed.unwrap_or(false),
            reward: reward.unwrap_or(0.0),
            reward_breakdown_json,
            reliability_failure_json,
            agent_name,
            harbor_task_ref,
            latency_ms,
            verifier_summary,
            artifacts_json,
            evidence_json: task.to_string(),
        });
    }
}

fn read_json_artifact(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading run evidence artifact {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {} as JSON", path.display()))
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

fn artifact_kind(path: &str) -> &'static str {
    if path.ends_with("prompt-run.json") {
        "prompt_run_evidence"
    } else if path.ends_with("task-results.json") {
        "task_results"
    } else if path.ends_with("run-report.json") {
        "run_report"
    } else if path.ends_with("-trace.json") {
        "trace"
    } else if path.ends_with(".json") {
        "json"
    } else if path.ends_with(".html") {
        "html"
    } else if path.ends_with(".md") {
        "markdown"
    } else {
        "artifact"
    }
}

fn now_unix_ms() -> Result<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?;
    i64::try_from(duration.as_millis()).context("current timestamp exceeds i64")
}

fn new_invocation_id(now_ms: i64) -> String {
    let counter = INVOCATION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("run-{now_ms}-{}-{counter}", std::process::id())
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

fn opt_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn opt_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn provenance_model(metadata: &EvidenceMetadata) -> String {
    metadata
        .model
        .clone()
        .or_else(|| {
            metadata
                .prompt_tasks
                .first()
                .and_then(|task| task.requested_model.clone())
        })
        .unwrap_or_else(|| "deterministic".to_string())
}

fn provenance_model_version(metadata: &EvidenceMetadata) -> Option<String> {
    let mut versions = metadata
        .prompt_tasks
        .iter()
        .filter_map(|task| task.response_model.as_deref())
        .filter(|version| !version.is_empty());
    let first = versions.next()?;
    versions
        .all(|version| version == first)
        .then(|| first.to_string())
}

fn provenance_temperature(metadata: &EvidenceMetadata) -> Option<f64> {
    if metadata.temperature.is_some() {
        return metadata.temperature;
    }
    if metadata.model.is_none() && metadata.prompt_tasks.is_empty() {
        return Some(0.0);
    }
    None
}

fn combined_hash(values: Vec<&str>) -> String {
    match values.as_slice() {
        [] => String::new(),
        [single] => (*single).to_string(),
        many => stable_hash_bytes(many.iter().map(|value| value.as_bytes())),
    }
}

fn declared_fixture_refs(spec_path: Option<&str>) -> Result<Vec<FixtureRef>> {
    let Some(spec_path) = spec_path else {
        return Ok(Vec::new());
    };
    let Ok(text) = std::fs::read_to_string(spec_path) else {
        eprintln!("warning: could not read eval spec for fixture refs {spec_path}; omitting");
        return Ok(Vec::new());
    };
    let Ok(spec) = serde_json::from_str::<EvalSpec>(&text) else {
        eprintln!("warning: could not parse {spec_path} as EvalSpec for fixture refs; omitting");
        return Ok(Vec::new());
    };
    Ok(spec.fixtures)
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

fn format_rfc3339_ms(unix_ms: i64) -> Result<String> {
    let nanos = i128::from(unix_ms) * 1_000_000;
    let timestamp =
        OffsetDateTime::from_unix_timestamp_nanos(nanos).context("building run timestamp")?;
    Ok(rfc3339_millis(timestamp))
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
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.outcome, "unknown");
        assert!(!outcome.quality_eligible);
        assert_eq!(outcome.failure_class.as_deref(), Some("execution"));
        assert_eq!(
            outcome.failure_code.as_deref(),
            Some("daedalus_execution_failed")
        );
        assert_eq!(outcome.retryable, Some(false));
        assert!(outcome.score.metric.is_none());
        assert!(outcome.score.point.is_none());
    }

    #[test]
    fn typed_terminal_transition_classifies_daedalus_input_failure() {
        let outcome = typed_reliability_outcome("input", "daedalus_scorer_failed");
        assert_eq!(outcome.status, "invalid");
        assert_eq!(outcome.outcome, "unknown");
        assert!(!outcome.quality_eligible);
        assert_eq!(outcome.failure_class.as_deref(), Some("input"));
        assert_eq!(
            outcome.failure_code.as_deref(),
            Some("daedalus_scorer_failed")
        );
        assert_eq!(outcome.retryable, Some(false));
        assert!(outcome.score.metric.is_none());
        assert!(outcome.score.point.is_none());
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
