//! The declarative eval specification and the shape of its aggregated result.
//!
//! Per backlog 004, a Crucible eval is *data*, not code: one [`EvalSpec`] names
//! the task, its inputs/outputs, the fixtures it runs over (by content
//! [`FixtureRef`]), the [`GraderManifest`] that scores it, the baselines it
//! compares against, how per-item scores aggregate, the uncertainty rule, and
//! the decision the result informs. The same spec drives a near-deterministic
//! eval and a human-judgment-heavy one with no change to core code — the
//! difference lives entirely in the declared grader mix.
//!
//! That grader mix is a closed enum of exactly three [`GraderKind`]s
//! (`deterministic | agentic | human`), deliberately **not** a plugin registry:
//! the runner branches on the kind, so the kind is rigid schema; everything a
//! human or a model reads (task, inputs/outputs, decision) stays free-form text.
//! There is no store, no blob backend, no daemon — the spec and its result
//! *are* the API (backlog 004 non-goals).
//!
//! [`Aggregate`] is the result shape every run emits: a headline score, its
//! confidence interval, and an optional [`PairedDelta`] against a baseline —
//! recording the [`crate::measure`] outputs so no rate is ever reported naked.
//!
//! The CLI can execute narrow, data-shaped spec runners: key-recall over either
//! a Daedalus `trials.jsonl` corpus or freshly produced Cerberus review artifacts,
//! and a prompt benchmark runner that makes Crucible's first live model call.
//! Those runner declarations are deliberately explicit; they name the corpus,
//! model config, and outputs to grade, while the metric and uncertainty still
//! flow through the same [`AggregationMethod`] and [`UncertaintyRule`] fields.

use serde::{de, Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::DeltaVerdict;

/// Schema identifier for a persisted [`EvalSpec`].
pub const EVAL_SPEC_SCHEMA: &str = "crucible.eval_spec.v1";

/// A content-addressed reference to a fixture input, by hash.
///
/// The hash *is* the identity — a digest of the fixture bytes (e.g. a sha256
/// hex), computed by the caller and stored verbatim. Crucible neither hashes nor
/// stores the bytes here: there is no blob backend (backlog 004), so a fixture
/// is *named*, not embedded. Serializes transparently as the bare hash string.
///
/// ```
/// use crucible_core::FixtureRef;
/// let f = FixtureRef("sha256:abc123".to_string());
/// assert_eq!(f.hash(), "sha256:abc123");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureRef(pub String);

impl FixtureRef {
    /// The content hash that identifies the fixture.
    pub fn hash(&self) -> &str {
        &self.0
    }
}

/// One of exactly three grader kinds.
///
/// A closed enum, deliberately **not** a plugin registry (backlog 004): the
/// runner dispatches on the kind, so a fourth kind is a deliberate core change,
/// not a registration. snake_case on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraderKind {
    /// A pure, reproducible check — schema validity, dedup, key-match. No model,
    /// no human, no network.
    Deterministic,
    /// A model / agentic judge, gated behind a [`crate::CalibrationRecord`].
    Agentic,
    /// A human adjudicator — the phone queue (backlog 005).
    Human,
}

/// One named grader in an eval's mix: an id plus which [`GraderKind`] it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grader {
    /// Stable grader id, e.g. `key_match` or `claude-judge`.
    pub id: String,
    /// Which of the three kinds this grader is.
    pub kind: GraderKind,
}

/// The declarative grader mix: the graders that score an eval, in declared
/// order, each one of exactly three [`GraderKind`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderManifest {
    /// The graders, in the order they run. Defaults to empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub graders: Vec<Grader>,
}

impl GraderManifest {
    /// Whether the manifest names no graders.
    pub fn is_empty(&self) -> bool {
        self.graders.is_empty()
    }
}

/// How per-item scores combine into an eval's headline number.
///
/// The two variants map onto the two interval methods the [`crate::measure`]
/// layer ships: a [`Proportion`](Self::Proportion) pairs with a Wilson interval,
/// a [`Mean`](Self::Mean) with a bootstrap interval. snake_case on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregationMethod {
    /// Fraction of items that passed — a single binomial proportion.
    #[default]
    Proportion,
    /// Arithmetic mean of per-item scores — a derived metric.
    Mean,
}

/// The interval method an eval attaches to its aggregate.
///
/// Mirrors the two [`crate::measure`] primitives: [`Wilson`](Self::Wilson) for a
/// single proportion (small-n safe), [`Bootstrap`](Self::Bootstrap) for a
/// derived/composite metric with no closed-form interval. snake_case on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntervalMethod {
    /// Wilson score interval — single binomial proportion.
    #[default]
    Wilson,
    /// Percentile bootstrap — derived/composite metric.
    Bootstrap,
}

/// The rule for attaching an uncertainty interval to an [`Aggregate`].
///
/// Backlog 003 requires every reported rate to carry an interval; this names
/// *which* interval and at what confidence. Defaults to a 95% Wilson interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UncertaintyRule {
    /// The interval method to apply.
    #[serde(default)]
    pub method: IntervalMethod,
    /// Target confidence level in `(0, 1)`, e.g. `0.95`.
    #[serde(
        default = "default_confidence",
        serialize_with = "crate::serde_util::serialize_finite"
    )]
    pub confidence: f64,
}

/// The runner family a declared eval spec can execute.
///
/// This is a closed enum, not an extension registry: adding a new runner means
/// adding a real Crucible-owned execution path. The first runner is the code
/// review key-recall benchmark surface that Threshold/Cerberus can optimize
/// against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    /// Score review findings against expected PR-review key rows.
    KeyRecall,
    /// Run authored prompt tasks against a model config and grade the text
    /// response with a deterministic rubric.
    PromptBenchmark,
    /// Grade authored candidate outputs against a rubric with a live model
    /// judge (backlog 012). The `GraderKind::Agentic` tier made real: the spec
    /// must declare an `Agentic` grader in [`EvalSpec::graders`] or the runner
    /// refuses before making a call.
    AgenticJudge,
    /// Execute one or more Harbor-framework tasks (Terminal-Bench 2.0's
    /// official harness) in a local Docker container via the `harbor` CLI
    /// subprocess, and grade on Harbor's own verifier reward (backlog/Powder
    /// crucible-034). Deterministic in Crucible's sense: the pass/fail bit
    /// comes from Harbor's own test script, not a model judge — no `Agentic`
    /// grader required.
    HarborTask,
}

/// One executable runner declaration inside an [`EvalSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSpec {
    /// Which runner family executes this spec.
    pub kind: RunnerKind,
    /// The corpus and candidate output source this runner consumes.
    pub corpus: CorpusSpec,
}

/// One Cerberus-produced review artifact and receipt bundle to grade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CerberusReceiptTask {
    /// Stable task id in the benchmark.
    pub task_id: String,
    /// Cerberus `ReviewArtifact` JSON, absolute or relative to the spec file.
    pub artifact: String,
    /// Cerberus `ReviewReceiptBundle.v1` JSON, absolute or relative to the spec
    /// file. Required so Crucible can distinguish a fresh producer artifact from
    /// an arbitrary JSON fixture.
    pub receipt_bundle: String,
    /// Daedalus Harbor scorer key (`tests/expected.json`), absolute or relative
    /// to the spec file.
    pub expected: String,
}

/// The first provider boundary for Crucible-owned prompt execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProvider {
    /// OpenAI-compatible Chat Completions through OpenRouter.
    OpenRouter,
}

/// One named system-prompt variant for a prompt benchmark comparison.
///
/// Variants live inside the authored model config so the task corpus and benchmark
/// id stay unchanged across a prompt-axis experiment. The CLI applies one variant
/// as a pure config transform; the selected name is persisted in run evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptVariant {
    /// Stable name used by `crucible run --prompt-variant`.
    pub id: String,
    /// Complete system prompt sent for every task in this variant.
    pub system_prompt: String,
}

/// Model config for a prompt benchmark runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptModelConfig {
    /// Provider adapter to use for the live model call.
    pub provider: ModelProvider,
    /// Provider model slug, e.g. `openai/gpt-4o-mini`.
    pub model: String,
    /// System prompt shared by every task in this benchmark when no named variant
    /// is selected.
    pub system_prompt: String,
    /// Named system-prompt variants for a prompt-axis experiment. Empty preserves
    /// the pre-variant schema and ordinary single-config execution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompt_variants: Vec<PromptVariant>,
    /// Environment variable that contains the provider credential.
    #[serde(default = "default_openrouter_credential_env")]
    pub credential_env: String,
    /// Optional output cap for the model call.
    #[serde(
        rename = "max_tokens",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_output_units: Option<u32>,
    /// Optional integer temperature. v0 intentionally supports only whole
    /// values, enough for deterministic `0` without pulling float equality into
    /// the schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<u32>,
    /// Agent harness/framework identity for this run, e.g. `claude-code`,
    /// `codex`, or `raw-api`. Optional and defaults to absent so a spec that
    /// predates this field (backlog 027) still loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Tool ids made available to the harness during this run, e.g. `bash`,
    /// `web_search`. Defaults to empty — either "no tools" or "not recorded"
    /// for a spec that predates this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_allowlist: Vec<String>,
    /// Per-request HTTP timeout override, in seconds, for this benchmark's
    /// live model calls (crucible-http-timeout-config: kimi-k2.6's long
    /// reasoning traces exceeded the runner's old fixed 60s timeout 8
    /// straight times, reading as absent through pure client infrastructure).
    /// Optional and defaults to absent so a spec that predates this field
    /// still loads; the runner's resolution order is this field, then
    /// `CRUCIBLE_REQUEST_TIMEOUT_SECS`, then a generous built-in default.
    /// This is measurement infrastructure, not model configuration — it is
    /// never read into `config_id`/scoring identity (see
    /// `merge_prompt_metadata` in `crucible::run_store`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_seconds: Option<u64>,
}

fn default_openrouter_credential_env() -> String {
    "OPENROUTER_API_KEY".to_string()
}

/// Why a named prompt variant could not be validated or applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptVariantError {
    #[error("prompt variant id is empty")]
    EmptyId,
    #[error("prompt variant {0:?} has an empty system_prompt")]
    EmptySystemPrompt(String),
    #[error("prompt variant id {0:?} is declared more than once")]
    DuplicateId(String),
    #[error("prompt variants {0:?} and {1:?} have identical system_prompt bodies")]
    DuplicateSystemPrompt(String, String),
    #[error("prompt variant id \"all\" is reserved for selecting every variant")]
    ReservedId,
    #[error("prompt variant {0:?} is not declared")]
    UnknownVariant(String),
    #[error("prompt variants are supported only for a prompt_benchmark runner, not {0:?}")]
    UnsupportedRunner(RunnerKind),
}

impl EvalSpec {
    /// Validate the named prompt variants carried by this spec's prompt config.
    /// Empty declarations preserve ordinary single-prompt execution.
    pub fn validate_prompt_variants(&self) -> Result<(), PromptVariantError> {
        let Some(runner) = &self.runner else {
            if self_has_prompt_variants(self) {
                return Err(PromptVariantError::UnsupportedRunner(RunnerKind::KeyRecall));
            }
            return Ok(());
        };
        if runner.kind != RunnerKind::PromptBenchmark {
            if self_has_prompt_variants(self) {
                return Err(PromptVariantError::UnsupportedRunner(runner.kind));
            }
            return Ok(());
        }
        let CorpusSpec::PromptBenchmark { config, .. } = &runner.corpus else {
            return Ok(());
        };
        validate_prompt_variant_list(&config.prompt_variants)
    }

    /// Return a copy of this spec with one named variant's system prompt selected.
    /// The benchmark id, authored tasks, rubric, and variant declaration remain
    /// unchanged; only the prompt-benchmark invocation config is transformed.
    pub fn apply_prompt_variant(&self, variant_id: &str) -> Result<Self, PromptVariantError> {
        self.validate_prompt_variants()?;
        let Some(runner) = &self.runner else {
            return Err(PromptVariantError::UnsupportedRunner(RunnerKind::KeyRecall));
        };
        let CorpusSpec::PromptBenchmark { config, tasks } = &runner.corpus else {
            return Err(PromptVariantError::UnsupportedRunner(runner.kind));
        };
        let variant = config
            .prompt_variants
            .iter()
            .find(|variant| variant.id == variant_id)
            .ok_or_else(|| PromptVariantError::UnknownVariant(variant_id.to_string()))?;
        let mut transformed = self.clone();
        transformed.runner = Some(RunnerSpec {
            kind: runner.kind,
            corpus: CorpusSpec::PromptBenchmark {
                config: PromptModelConfig {
                    system_prompt: variant.system_prompt.clone(),
                    ..config.clone()
                },
                tasks: tasks.clone(),
            },
        });
        Ok(transformed)
    }
}

fn self_has_prompt_variants(spec: &EvalSpec) -> bool {
    matches!(
        spec.runner.as_ref().map(|runner| &runner.corpus),
        Some(CorpusSpec::PromptBenchmark { config, .. }) if !config.prompt_variants.is_empty()
    )
}

fn validate_prompt_variant_list(variants: &[PromptVariant]) -> Result<(), PromptVariantError> {
    let mut ids = std::collections::HashSet::new();
    let mut prompts = std::collections::HashMap::new();
    for variant in variants {
        if variant.id.trim().is_empty() {
            return Err(PromptVariantError::EmptyId);
        }
        if variant.id == "all" {
            return Err(PromptVariantError::ReservedId);
        }
        if variant.system_prompt.trim().is_empty() {
            return Err(PromptVariantError::EmptySystemPrompt(variant.id.clone()));
        }
        if !ids.insert(variant.id.as_str()) {
            return Err(PromptVariantError::DuplicateId(variant.id.clone()));
        }
        if let Some(previous_id) =
            prompts.insert(variant.system_prompt.as_str(), variant.id.as_str())
        {
            return Err(PromptVariantError::DuplicateSystemPrompt(
                previous_id.to_string(),
                variant.id.clone(),
            ));
        }
    }
    Ok(())
}

/// One authored prompt task plus a deterministic rubric.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBenchmarkTask {
    /// Stable task id in the benchmark.
    pub task_id: String,
    /// Optional reporting stratum for class-balanced batteries, e.g.
    /// `code_output` or `long_context_extraction`. Older prompt benchmarks leave
    /// this empty and still deserialize normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// One-line human description of what this task tests, e.g. "model must
    /// recall the exact API key from a long context window". Purely
    /// presentational — surfaced by `serve`'s task drill-down and never read
    /// by grading or identity. `None` for a task authored before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional prompt context file, absolute or relative to the spec file. The
    /// runner prepends its content to `prompt` before the model call. This keeps
    /// long-context fixtures committed as readable files instead of huge escaped
    /// JSON strings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_file: Option<String>,
    /// User prompt for this task.
    pub prompt: String,
    /// Deterministic rubric applied to the model response.
    pub expectation: PromptExpectation,
    /// Non-gating checks evaluated against the same model response. These are
    /// persisted for observability but do not affect the task pass/fail bit or
    /// headline score.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked: Vec<TrackedCheck>,
}

/// A named, non-gating prompt check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedCheck {
    /// Stable check id within its task.
    pub id: String,
    /// Deterministic rubric applied to the model response.
    pub expectation: PromptExpectation,
}

/// Deterministic rubric for prompt benchmarks (backlog 017: the closed-enum
/// grader library, broadened past the original `Exact`/`Contains` pair).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PromptExpectation {
    /// The trimmed model response must exactly equal `value`.
    Exact { value: String },
    /// The model response must contain `value`.
    Contains { value: String },
    /// The model response must contain `value`, case-insensitively.
    CaseInsensitiveContains { value: String },
    /// The model response must match the regular expression `pattern`
    /// (unanchored — matches anywhere in the response, per `regex::is_match`).
    /// A pattern that fails to compile is a spec/validation error, not a
    /// grading-time panic; the runner checks this before it makes any model
    /// call.
    Regex { pattern: String },
    /// The trimmed model response must parse as JSON and exactly equal `value`.
    /// This is stricter than text containment: prose around the JSON fails.
    StrictJson { value: Value },
    /// The model response is written to `solution.py` and graded by executing
    /// `test_source` as a committed Python test in an isolated temporary
    /// directory. The runner uses `python3 -I`, clears the environment, and
    /// kills the child after `timeout_ms` (default 3000).
    PythonUnitTest {
        test_source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
}

/// Model config for an agentic judge runner (backlog 012).
///
/// `judge_prompt` is the shared judge framing — the rubric protocol and the
/// verdict format every task's judge call is instructed to follow. Per-task
/// rubric text in [`AgenticJudgeTask::rubric`] is appended per call, not
/// substituted for it: the shared framing is what makes the verdict format
/// (and therefore [`crate::provenance::Provenance::rubric_hash`]) stable
/// across tasks in the same benchmark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgenticJudgeConfig {
    /// Provider adapter to use for the live judge call.
    pub provider: ModelProvider,
    /// Provider model slug for the judge, e.g. `anthropic/claude-opus-4`.
    pub model: String,
    /// Shared judge instructions: framing, grading discipline, and the
    /// required `VERDICT: PASS`/`VERDICT: FAIL` output protocol.
    pub judge_prompt: String,
    /// Environment variable that contains the provider credential.
    #[serde(default = "default_openrouter_credential_env")]
    pub credential_env: String,
    /// Optional integer temperature (see [`PromptModelConfig::temperature`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<u32>,
    /// The model slug that generated the candidate outputs this judge scores,
    /// when known. Enables the self-evaluation bias check (report §6's
    /// self-preference bias table: "judge prefers outputs from same model
    /// family"): the runner compares this against `model`'s
    /// [`crate::model_family`] and records the risk on the
    /// [`crate::CalibrationRecord`] rather than silently allowing it.
    /// `None` when the generator is unrecorded — the calibration record then
    /// reports no generator and no risk, not a false "different family".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator_model: Option<String>,
    /// Agent harness/framework identity for this run (see
    /// [`PromptModelConfig::harness`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Tool ids made available to the judge harness during this run (see
    /// [`PromptModelConfig::tool_allowlist`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_allowlist: Vec<String>,
    /// When `true`, the runner re-issues every decisive (non-`UNKNOWN`)
    /// calibration call with a cosmetically reordered prompt (rubric and
    /// candidate sections swapped) and records the fraction of verdicts that
    /// flip under that purely cosmetic perturbation on the judge's
    /// [`crate::CalibrationRecord`]. *Evaluating Scoring Bias in
    /// LLM-as-a-Judge* (arXiv:2506.22316) found cosmetic prompt perturbations
    /// move scores in judge-specific directions — a single calibration run
    /// cannot detect this on its own. Defaults to `false`: the check doubles
    /// the judge calls for the calibration set, so it is opt-in per run, not
    /// automatic.
    #[serde(default)]
    pub format_sensitivity_check: bool,
    /// Path to a prior run's `agentic-judge-run.json` evidence file over the
    /// *same* calibration probe set. When present, the runner compares this
    /// run's calibration verdicts against that prior run's by task id and
    /// records the flip rate + this run's timestamp as
    /// [`crate::CalibrationRecord::drift_flip_rate`]/`drift_checked_at`
    /// (backlog 970's drift check — "the same judge+prompt re-run on a
    /// different day swings 8-15%", Scale AI — a fragility a single run cannot
    /// see on its own). `None` (the default): no drift check is performed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_evidence_path: Option<std::path::PathBuf>,
}

/// One candidate output for the judge to score against a rubric.
///
/// A task with `expected_pass: None` is a real candidate: the judge's verdict
/// *is* the score contribution (backlog 012's "judge-gaming guard" needs at
/// least one task with known ground truth to test against, so a corpus of
/// only unknown-truth tasks is real but ungated). A task with
/// `expected_pass: Some(_)` is a calibration probe — most commonly the
/// judge-gaming canary: an obviously-bad candidate with
/// `expected_pass: Some(false)` and `refuse_on_mismatch: true`, wired so a
/// judge that rubber-stamps it refuses the whole run rather than silently
/// shipping an untrustworthy score.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgenticJudgeTask {
    /// Stable task id in the benchmark.
    pub task_id: String,
    /// The candidate output the judge scores.
    pub candidate: String,
    /// Task-specific rubric text, appended to the config's shared judge
    /// framing for this call.
    pub rubric: String,
    /// Known ground truth for this task, when it has one. Present only for
    /// calibration probes/canaries; absent for real candidates being judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_pass: Option<bool>,
    /// When `true` and `expected_pass` is set, a verdict that disagrees with
    /// `expected_pass` refuses the whole run (`anyhow::bail!`s out of the
    /// runner) instead of only counting as a miss. This is the judge-gaming
    /// guard: set it on a canary the judge must reject.
    #[serde(default)]
    pub refuse_on_mismatch: bool,
    /// An optional known-perfect answer for this task's rubric, injected into
    /// the judge's user prompt labeled as a reference exemplar — never as the
    /// candidate. *Evaluating Scoring Bias in LLM-as-a-Judge* (arXiv:2506.22316)
    /// found this reliably improves scoring accuracy across judges and
    /// normalizes skewed scoring tendencies. `None` when no reference answer
    /// is available; the judge then scores from the rubric alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// Shared Harbor invocation config for a `harbor_task` runner's corpus
/// (backlog/Powder crucible-034): the required agent identity label and optional
/// model for one `harbor run` subprocess per task. A custom agent import path can
/// replace the named Harbor agent selection without changing that identity label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborRunConfig {
    /// Required stable Harbor agent identity label, e.g. `oracle` or `omp`,
    /// retained in receipts and config identity. When `agent_import_path` is
    /// absent, this label is also passed to Harbor via `-a`; custom imports use
    /// only `--agent-import-path` and do not pass this label to Harbor.
    pub agent: String,
    /// Optional Python import path for a custom Harbor agent class, formatted as
    /// `<module>:<Class>` (for example, `omp_harbor_agent:OmpLocal`). When set,
    /// the Harbor host process imports this class with the EvalSpec parent
    /// directory as its child-process-only `PYTHONPATH` root; `agent` remains
    /// the stable receipt/config identity label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_import_path: Option<String>,
    /// Model slug passed to Harbor's `--model`, when the agent needs one.
    /// `None` for agents like `oracle` that don't call a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Per-task subprocess wall-clock budget in milliseconds before the
    /// runner kills the `harbor run` child and records the task as failed.
    /// Defaults to Harbor's own task-level 600s timeout when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_timeout_ms: Option<u64>,
    /// The sandbox's declared [`ResourceEnvelope`] (backlog 974). `None`
    /// when the corpus author never declared one — `compare_configs`
    /// (`crucible::run_store`) treats a comparison as infra-uncontrolled in
    /// that case, not as "no infra effect possible."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_envelope: Option<ResourceEnvelope>,
    /// Deterministic key/value options forwarded to the selected Harbor agent.
    /// Keys are sorted on the wire and validated by the Harbor runner before spawn.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_agent_kwargs"
    )]
    pub agent_kwargs: BTreeMap<String, String>,
    /// Host names the Harbor agent may contact. This is separate from the task
    /// container's network authority and is sorted and validated before spawn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_allowed_hosts: Vec<String>,
}

fn deserialize_agent_kwargs<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct AgentKwargsVisitor;

    impl<'de> de::Visitor<'de> for AgentKwargsVisitor {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of unique string Harbor agent kwargs")
        }

        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: de::MapAccess<'de>,
        {
            let mut kwargs = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, String>()? {
                if kwargs.insert(key.clone(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate Harbor agent kwarg key {key:?}"
                    )));
                }
            }
            Ok(kwargs)
        }
    }

    deserializer.deserialize_map(AgentKwargsVisitor)
}

/// A declared resource envelope for an env-backed runner (backlog 974).
/// Anthropic's infrastructure-noise finding (Feb 2026) found container
/// CPU/RAM headroom-vs-limit configuration ALONE produced a 6
/// percentage-point swing (p<0.01) on Terminal-Bench 2.0 — larger than the
/// gap between top models. Integer fields only (millicores, not fractional
/// cores; a percentage, not a raw ratio) so this type stays `Eq`-comparable
/// like the rest of the declarative spec surface — `compare_configs` needs
/// exact equality, not fuzzy numeric comparison, to decide "these two runs'
/// envelopes matched."
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceEnvelope {
    /// CPU allocation in millicores (`1000` = one core). `None` when
    /// undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millicores: Option<u32>,
    /// Memory limit in megabytes. `None` when undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Requested-vs-limit headroom, as a percentage of the configured hard
    /// limit (e.g. `50` means the sandbox requests half of its limit) — the
    /// specific axis Anthropic's finding isolated. `None` when undeclared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_percent: Option<u32>,
}

/// One Harbor task directory to execute (backlog/Powder crucible-034).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborTaskSpec {
    /// Stable task id in the benchmark.
    pub task_id: String,
    /// Path to a Harbor task directory (containing `task.toml`), absolute or
    /// relative to the spec file. Harbor requires this path (and the spec's
    /// own checkout) to live under `$HOME`: Colima's default config only
    /// bind-mounts `$HOME` into its Docker VM, so a task directory outside it
    /// resolves as empty inside the container and fails with
    /// `RewardFileNotFoundError` — a Harbor/Colima interaction, not a runner
    /// bug. The runner refuses before spawning `harbor` when this isn't met.
    pub task_dir: String,
}

/// The source of examples and candidate outputs for a declared runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum CorpusSpec {
    /// A Daedalus arena directory plus one Daedalus `trials.jsonl` file.
    ///
    /// Each selected trial supplies candidate findings for one task. The runner
    /// grades those findings against
    /// `<arena_dir>/tasks/<task_id>/tests/expected.json`.
    DaedalusTrials {
        /// Daedalus arena directory, absolute or relative to the spec file.
        arena_dir: String,
        /// Daedalus trials JSONL file, absolute or relative to the spec file.
        trials_jsonl: String,
        /// Candidate id to select from the trials file.
        candidate_id: String,
        /// Optional allowlist of task ids. Empty means every trial for the
        /// candidate in the file.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tasks: Vec<String>,
    },
    /// Fresh Cerberus review artifacts handed off with receipt bundles.
    ///
    /// Each task supplies a validated Cerberus artifact plus the Harbor scorer
    /// key Crucible owns. Cerberus remains the producer; Crucible owns the score,
    /// interval, and evidence record.
    CerberusReceiptBundles {
        /// Candidate id to attribute these Cerberus artifacts to.
        candidate_id: String,
        /// Cerberus-produced task outputs to grade.
        tasks: Vec<CerberusReceiptTask>,
    },
    /// Crucible-authored prompt tasks run against a model config.
    PromptBenchmark {
        /// Model provider/config under test.
        config: PromptModelConfig,
        /// Authored prompt tasks to execute and grade.
        tasks: Vec<PromptBenchmarkTask>,
    },
    /// Crucible-authored candidate outputs graded by a live agentic judge
    /// (backlog 012).
    AgenticJudge {
        /// Judge model provider/config under test.
        config: AgenticJudgeConfig,
        /// Candidate outputs and calibration probes to judge.
        tasks: Vec<AgenticJudgeTask>,
    },
    /// Local Harbor task directories executed via the `harbor` CLI (backlog/
    /// Powder crucible-034).
    HarborTasks {
        /// Shared agent/model config every task in this corpus runs with.
        config: HarborRunConfig,
        /// Harbor task directories to execute.
        tasks: Vec<HarborTaskSpec>,
    },
}

impl Default for UncertaintyRule {
    fn default() -> Self {
        Self {
            method: IntervalMethod::Wilson,
            confidence: default_confidence(),
        }
    }
}

fn default_confidence() -> f64 {
    0.95
}

/// A declarative evaluation specification: the whole eval as data.
///
/// Names everything needed to run and judge one eval family. `task`, `inputs`,
/// `outputs`, and `decision` are free-form text (read by humans and models);
/// `fixtures`, `graders`, `aggregation`, and `uncertainty` are the rigid schema
/// the runner branches on. Carries a `schema_version` so a persisted spec
/// round-trips across versions; optional fields default so an older or
/// hand-written spec still loads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalSpec {
    /// Schema identifier; defaults to [`EVAL_SPEC_SCHEMA`] for specs that predate
    /// the field. A present value is validated on load — an unknown schema is
    /// rejected, not assumed v1.
    #[serde(
        default = "eval_spec_schema",
        deserialize_with = "deserialize_eval_spec_schema"
    )]
    pub schema_version: String,
    /// Stable eval id, e.g. `pr-review-key-recall-v0`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Human display name, distinct from `id` — operator feedback (2026-07-09)
    /// was that a raw slug id makes a poor UI heading. Purely presentational:
    /// `None` for a spec that predates this field, and never read by identity,
    /// scoring, or `config_id` derivation. Serve/CLI surfaces prefer this over
    /// `id`/`task` wherever a human-facing title is shown; the slug remains
    /// the identity everywhere else (run rows, config comparisons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional project/workflow grouping for UI sorting and filtering. Older
    /// specs leave this absent and still deserialize normally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The task this eval measures, e.g. `code-review`.
    pub task: String,
    /// Free-form description of the inputs the eval consumes. Defaults to empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub inputs: String,
    /// Free-form description of the outputs the eval scores. Defaults to empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub outputs: String,
    /// The fixtures this eval runs over, by content hash. Defaults to empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixtures: Vec<FixtureRef>,
    /// The declarative grader mix. Defaults to empty.
    #[serde(default, skip_serializing_if = "GraderManifest::is_empty")]
    pub graders: GraderManifest,
    /// Named baseline configs to compare against, e.g. `known-good`, `known-bad`.
    /// Defaults to empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub baselines: Vec<String>,
    /// How per-item scores aggregate to the headline number.
    #[serde(default)]
    pub aggregation: AggregationMethod,
    /// The rule for attaching uncertainty to the aggregate.
    #[serde(default)]
    pub uncertainty: UncertaintyRule,
    /// The decision this eval informs, in one human sentence. Defaults to empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision: String,
    /// The smallest absolute rate delta that would change `decision` — the
    /// effect this eval actually needs to be able to see. `crucible validate`
    /// warns (does not error) when the declared task count cannot resolve
    /// this effect at `(alpha=0.05, power=0.8)`, using a conservative
    /// one-sample proxy (`required_sample_size` at a worst-case 0.5
    /// baseline) since no paired discordance data exists before a run.
    /// `None` when the author has not declared one — Kotawala's resolution
    /// diagnostic (arXiv:2605.30315) still applies retrospectively via
    /// `runs compare`'s `resolution` field regardless of this being set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effect_of_interest: Option<f64>,
    /// Executable runner declaration. Omitted specs are definition-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<RunnerSpec>,
}

fn eval_spec_schema() -> String {
    EVAL_SPEC_SCHEMA.to_string()
}

fn deserialize_eval_spec_schema<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::serde_util::expect_schema(deserializer, EVAL_SPEC_SCHEMA)
}

/// A paired-configuration delta against a baseline, recorded only when one was
/// computed.
///
/// Records a [`crate::PairedComparison`] outcome for persistence: the point delta
/// on the shared metric, the McNemar two-sided p-value, and the [`DeltaVerdict`]
/// that says whether the delta cleared the noise floor. Storing the verdict (not
/// just the p-value) keeps "refuse to report a delta you cannot defend" legible
/// in the artifact itself.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PairedDelta {
    /// The point estimate of the delta (B − A) on the shared metric.
    #[serde(serialize_with = "crate::serde_util::serialize_finite")]
    pub delta: f64,
    /// McNemar two-sided p-value for the paired comparison.
    #[serde(serialize_with = "crate::serde_util::serialize_finite")]
    pub p_value: f64,
    /// Whether the delta is signal or sits inside the noise floor.
    pub verdict: DeltaVerdict,
}

/// The aggregated result of an eval run: a score that never travels without its
/// uncertainty.
///
/// Distinct from [`AggregationMethod`] (the *method* a spec declares); this is
/// the computed *result*. Backlog 003: every score ships with an interval, and a
/// [`PairedDelta`] is attached only when a paired comparison was run.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Aggregate {
    /// The headline score (a pass rate, a mean, …).
    #[serde(serialize_with = "crate::serde_util::serialize_finite")]
    pub score: f64,
    /// The confidence interval `(lower, upper)` around `score`.
    #[serde(serialize_with = "crate::serde_util::serialize_finite_pair")]
    pub ci: (f64, f64),
    /// The paired delta against a baseline, when one was computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_delta: Option<PairedDelta>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_ref_serializes_as_bare_hash_string() {
        let f = FixtureRef("sha256:abc123".to_string());
        assert_eq!(serde_json::to_string(&f).unwrap(), "\"sha256:abc123\"");
        let back: FixtureRef = serde_json::from_str("\"sha256:abc123\"").unwrap();
        assert_eq!(f, back);
        assert_eq!(back.hash(), "sha256:abc123");
    }

    #[test]
    fn grader_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&GraderKind::Deterministic).unwrap(),
            "\"deterministic\""
        );
        assert_eq!(
            serde_json::to_string(&GraderKind::Agentic).unwrap(),
            "\"agentic\""
        );
        assert_eq!(
            serde_json::to_string(&GraderKind::Human).unwrap(),
            "\"human\""
        );
        let k: GraderKind = serde_json::from_str("\"human\"").unwrap();
        assert_eq!(k, GraderKind::Human);
    }

    #[test]
    fn aggregation_and_interval_methods_default() {
        assert_eq!(AggregationMethod::default(), AggregationMethod::Proportion);
        assert_eq!(IntervalMethod::default(), IntervalMethod::Wilson);
    }

    #[test]
    fn uncertainty_rule_defaults_to_wilson_95() {
        let u = UncertaintyRule::default();
        assert_eq!(u.method, IntervalMethod::Wilson);
        assert_eq!(u.confidence, 0.95);
        // An empty object fills both field defaults, not f64's 0.0.
        let from_empty: UncertaintyRule = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty, u);
    }

    #[test]
    fn minimal_spec_serializes_to_golden_and_round_trips() {
        let spec = EvalSpec {
            schema_version: EVAL_SPEC_SCHEMA.to_string(),
            id: String::new(),
            title: None,
            context: None,
            task: "code-review".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: GraderManifest::default(),
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: None,
        };
        // Every empty optional is skipped; only the required + non-empty
        // structured fields remain.
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(
            json,
            r#"{"schema_version":"crucible.eval_spec.v1","task":"code-review","aggregation":"proportion","uncertainty":{"method":"wilson","confidence":0.95}}"#
        );
        let back: EvalSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, back);
    }

    #[test]
    fn bare_spec_fills_all_defaults() {
        // A spec naming only its task must load, defaulting schema, aggregation,
        // uncertainty, and every collection.
        let spec: EvalSpec = serde_json::from_str(r#"{"task":"code-review"}"#).unwrap();
        assert_eq!(spec.schema_version, EVAL_SPEC_SCHEMA);
        assert!(spec.id.is_empty());
        assert!(spec.context.is_none());
        assert_eq!(spec.task, "code-review");
        assert_eq!(spec.aggregation, AggregationMethod::Proportion);
        assert_eq!(spec.uncertainty, UncertaintyRule::default());
        assert!(spec.fixtures.is_empty());
        assert!(spec.graders.is_empty());
        assert!(spec.baselines.is_empty());
        assert!(spec.runner.is_none());
    }

    #[test]
    fn full_spec_round_trips_with_mixed_graders() {
        let spec = EvalSpec {
            schema_version: EVAL_SPEC_SCHEMA.to_string(),
            id: "code-review-calibration-v0".to_string(),
            title: Some("Code review calibration".to_string()),
            context: Some("code-review".to_string()),
            task: "code-review".to_string(),
            inputs: "Cerberus ReviewArtifact over a diff".to_string(),
            outputs: "matched / disputed / missed".to_string(),
            fixtures: vec![
                FixtureRef("sha256:aa".to_string()),
                FixtureRef("sha256:bb".to_string()),
            ],
            graders: GraderManifest {
                graders: vec![
                    Grader {
                        id: "key_match".to_string(),
                        kind: GraderKind::Deterministic,
                    },
                    Grader {
                        id: "claude-judge".to_string(),
                        kind: GraderKind::Agentic,
                    },
                    Grader {
                        id: "operator".to_string(),
                        kind: GraderKind::Human,
                    },
                ],
            },
            baselines: vec!["known-good".to_string(), "known-bad".to_string()],
            aggregation: AggregationMethod::Mean,
            uncertainty: UncertaintyRule {
                method: IntervalMethod::Bootstrap,
                confidence: 0.9,
            },
            decision: "ship the config with the higher calibrated keep-rate".to_string(),
            min_effect_of_interest: None,
            runner: Some(RunnerSpec {
                kind: RunnerKind::KeyRecall,
                corpus: CorpusSpec::DaedalusTrials {
                    arena_dir: "../daedalus/arenas/pr-review-v0".to_string(),
                    trials_jsonl: "../daedalus/runs/freeze/trials.jsonl".to_string(),
                    candidate_id: "probe-oneshot".to_string(),
                    tasks: vec!["py-file-cache".to_string()],
                },
            }),
        };
        let json = serde_json::to_string(&spec).unwrap();
        let back: EvalSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(spec, back);
        assert_eq!(back.graders.graders.len(), 3);
        assert_eq!(back.title.as_deref(), Some("Code review calibration"));
        assert_eq!(back.context.as_deref(), Some("code-review"));
        assert_eq!(back.graders.graders[1].kind, GraderKind::Agentic);
        assert_eq!(back.runner.unwrap().kind, RunnerKind::KeyRecall);
    }

    #[test]
    fn eval_spec_context_is_additive_and_skipped_when_absent() {
        let old: EvalSpec = serde_json::from_str(
            r#"{"schema_version":"crucible.eval_spec.v1","task":"prompt-smoke"}"#,
        )
        .unwrap();
        assert!(old.context.is_none());

        let mut with_context = old;
        with_context.context = Some("smoke".to_string());
        let json = serde_json::to_string(&with_context).unwrap();
        assert!(json.contains(r#""context":"smoke""#), "{json}");

        with_context.context = None;
        let json = serde_json::to_string(&with_context).unwrap();
        assert!(
            !json.contains("context"),
            "absent context must be omitted, not serialized as null: {json}"
        );
    }

    #[test]
    fn eval_spec_title_is_additive_and_skipped_when_absent() {
        // An old spec that predates `title` must still parse identically —
        // display-only fields cannot break existing fixtures.
        let old: EvalSpec = serde_json::from_str(
            r#"{"schema_version":"crucible.eval_spec.v1","task":"prompt-smoke"}"#,
        )
        .unwrap();
        assert!(old.title.is_none());

        let mut with_title = old;
        with_title.title = Some("Prompt smoke test".to_string());
        let json = serde_json::to_string(&with_title).unwrap();
        assert!(json.contains(r#""title":"Prompt smoke test""#), "{json}");
        let back: EvalSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back.title.as_deref(), Some("Prompt smoke test"));

        with_title.title = None;
        let json = serde_json::to_string(&with_title).unwrap();
        assert!(
            !json.contains("title"),
            "absent title must be omitted, not serialized as null: {json}"
        );
    }

    #[test]
    fn cerberus_receipt_bundle_corpus_round_trips() {
        let corpus = CorpusSpec::CerberusReceiptBundles {
            candidate_id: "cerberus-live".to_string(),
            tasks: vec![CerberusReceiptTask {
                task_id: "ratio-zero".to_string(),
                artifact: "../runs/ratio-zero/artifact.json".to_string(),
                receipt_bundle: "../runs/ratio-zero/receipt-bundle.json".to_string(),
                expected:
                    "../../daedalus/arenas/cerberus-fixture-v0/tasks/ratio-zero/tests/expected.json"
                        .to_string(),
            }],
        };
        let json = serde_json::to_string(&corpus).unwrap();
        assert!(
            json.contains(r#""source":"cerberus_receipt_bundles""#),
            "corpus source is stable: {json}"
        );
        let back: CorpusSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, corpus);
    }

    #[test]
    fn prompt_benchmark_corpus_round_trips() {
        let corpus = CorpusSpec::PromptBenchmark {
            config: PromptModelConfig {
                provider: ModelProvider::OpenRouter,
                model: "openai/gpt-4o-mini".to_string(),
                system_prompt: "Answer exactly.".to_string(),
                credential_env: "OPENROUTER_API_KEY".to_string(),
                max_output_units: Some(8),
                temperature: Some(0),
                harness: None,
                tool_allowlist: Vec::new(),
                request_timeout_seconds: None,
                prompt_variants: Vec::new(),
            },
            tasks: vec![PromptBenchmarkTask {
                task_id: "exact-word".to_string(),
                class: Some("format_adherence".to_string()),
                summary: None,
                context_file: None,
                prompt: "Reply with exactly: crucible-smoke".to_string(),
                expectation: PromptExpectation::Exact {
                    value: "crucible-smoke".to_string(),
                },
                tracked: Vec::new(),
            }],
        };
        let json = serde_json::to_string(&corpus).unwrap();
        assert!(
            json.contains(r#""source":"prompt_benchmark""#),
            "corpus source is stable: {json}"
        );
        assert!(
            !json.contains("harness")
                && !json.contains("tool_allowlist")
                && !json.contains("tracked")
                && !json.contains("summary"),
            "absent harness/tool_allowlist/tracked/summary are omitted, not written as null/empty: {json}"
        );
        let back: CorpusSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, corpus);
    }

    #[test]
    fn prompt_benchmark_tracked_checks_are_additive() {
        let json = r#"{
            "source": "prompt_benchmark",
            "config": {
                "provider": "open_router",
                "model": "openai/gpt-4o-mini",
                "system_prompt": "Answer exactly.",
                "credential_env": "OPENROUTER_API_KEY"
            },
            "tasks": [{
                "task_id": "exact-word",
                "prompt": "Reply with exactly: crucible-smoke",
                "expectation": { "kind": "exact", "value": "crucible-smoke" },
                "tracked": [{
                    "id": "mentions-smoke",
                    "expectation": { "kind": "contains", "value": "smoke" }
                }]
            }]
        }"#;
        let corpus: CorpusSpec = serde_json::from_str(json).unwrap();
        let CorpusSpec::PromptBenchmark { tasks, .. } = corpus else {
            panic!("expected prompt_benchmark corpus");
        };
        assert_eq!(tasks[0].tracked.len(), 1);
        assert_eq!(tasks[0].tracked[0].id, "mentions-smoke");
    }

    #[test]
    fn prompt_benchmark_task_summary_is_additive_and_skipped_when_absent() {
        // A task authored before `summary` existed must still parse.
        let json = r#"{
            "source": "prompt_benchmark",
            "config": {
                "provider": "open_router",
                "model": "openai/gpt-4o-mini",
                "system_prompt": "Answer exactly.",
                "credential_env": "OPENROUTER_API_KEY"
            },
            "tasks": [{
                "task_id": "exact-word",
                "prompt": "Reply with exactly: crucible-smoke",
                "expectation": { "kind": "exact", "value": "crucible-smoke" }
            }]
        }"#;
        let corpus: CorpusSpec = serde_json::from_str(json).unwrap();
        let CorpusSpec::PromptBenchmark { mut tasks, .. } = corpus else {
            panic!("expected prompt_benchmark corpus");
        };
        assert!(tasks[0].summary.is_none());

        tasks[0].summary = Some("Model must reply with the exact smoke token.".to_string());
        let json = serde_json::to_string(&tasks[0]).unwrap();
        assert!(
            json.contains(r#""summary":"Model must reply with the exact smoke token.""#),
            "{json}"
        );
        let back: PromptBenchmarkTask = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.summary.as_deref(),
            Some("Model must reply with the exact smoke token.")
        );
    }

    #[test]
    fn prompt_model_config_round_trips_harness_and_tool_allowlist() {
        let config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "openai/gpt-4o-mini".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: Some("claude-code".to_string()),
            tool_allowlist: vec!["bash".to_string(), "web_search".to_string()],
            request_timeout_seconds: None,
            prompt_variants: Vec::new(),
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains(r#""harness":"claude-code""#), "{json}");
        assert!(
            json.contains(r#""tool_allowlist":["bash","web_search"]"#),
            "{json}"
        );
        let back: PromptModelConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn prompt_model_config_without_harness_or_tools_deserializes_with_defaults() {
        // A spec authored before backlog 027 has neither field; it must still
        // load, defaulting harness to absent and tool_allowlist to empty —
        // config identity gains the fields without breaking old specs.
        let json = r#"{
            "provider": "open_router",
            "model": "openai/gpt-4o-mini",
            "system_prompt": "Answer exactly.",
            "credential_env": "OPENROUTER_API_KEY"
        }"#;
        let config: PromptModelConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.harness, None);
        assert!(config.tool_allowlist.is_empty());
    }

    #[test]
    fn prompt_model_config_round_trips_request_timeout_seconds() {
        let config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "openai/gpt-4o-mini".to_string(),
            system_prompt: "Answer exactly.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: Some(8),
            temperature: Some(0),
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: Some(900),
            prompt_variants: Vec::new(),
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains(r#""request_timeout_seconds":900"#), "{json}");
        let back: PromptModelConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn prompt_model_config_without_request_timeout_seconds_deserializes_with_default() {
        // A spec authored before crucible-http-timeout-config has no field at
        // all; it must still load, leaving the runner's own env/default
        // resolution to pick the timeout.
        let json = r#"{
            "provider": "open_router",
            "model": "openai/gpt-4o-mini",
            "system_prompt": "Answer exactly.",
            "credential_env": "OPENROUTER_API_KEY"
        }"#;
        let config: PromptModelConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.request_timeout_seconds, None);
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            !json.contains("request_timeout_seconds"),
            "absent request_timeout_seconds is omitted, not written as null: {json}"
        );
    }

    #[test]
    fn prompt_variants_round_trip_and_apply_without_changing_tasks() {
        let base_config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "openai/gpt-4o-mini".to_string(),
            system_prompt: "bare".to_string(),
            prompt_variants: vec![
                PromptVariant {
                    id: "skill_off".to_string(),
                    system_prompt: "bare".to_string(),
                },
                PromptVariant {
                    id: "skill_on".to_string(),
                    system_prompt: "Use the skill.".to_string(),
                },
            ],
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: None,
            temperature: Some(0),
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: None,
        };
        let tasks = vec![PromptBenchmarkTask {
            task_id: "marker".to_string(),
            class: None,
            summary: None,
            context_file: None,
            prompt: "Reply marker".to_string(),
            expectation: PromptExpectation::Contains {
                value: "marker".to_string(),
            },
            tracked: Vec::new(),
        }];
        let spec = EvalSpec {
            schema_version: EVAL_SPEC_SCHEMA.to_string(),
            id: "prompt-variants-v0".to_string(),
            title: None,
            context: None,
            task: "prompt benchmark".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: GraderManifest {
                graders: vec![Grader {
                    id: "deterministic".to_string(),
                    kind: GraderKind::Deterministic,
                }],
            },
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: Some(RunnerSpec {
                kind: RunnerKind::PromptBenchmark,
                corpus: CorpusSpec::PromptBenchmark {
                    config: base_config,
                    tasks: tasks.clone(),
                },
            }),
        };
        spec.validate_prompt_variants().unwrap();
        let transformed = spec.apply_prompt_variant("skill_on").unwrap();
        let CorpusSpec::PromptBenchmark {
            config,
            tasks: transformed_tasks,
        } = transformed.runner.unwrap().corpus
        else {
            panic!("expected prompt benchmark corpus");
        };
        assert_eq!(config.system_prompt, "Use the skill.");
        assert_eq!(config.prompt_variants.len(), 2);
        assert_eq!(transformed_tasks, tasks);
        let json = serde_json::to_string(&spec).unwrap();
        let back: EvalSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, spec);
    }

    #[test]
    fn prompt_variants_refuse_duplicates_empty_values_and_unsupported_runners() {
        let mut config = PromptModelConfig {
            provider: ModelProvider::OpenRouter,
            model: "openai/gpt-4o-mini".to_string(),
            system_prompt: "bare".to_string(),
            prompt_variants: vec![
                PromptVariant {
                    id: "same".to_string(),
                    system_prompt: "one".to_string(),
                },
                PromptVariant {
                    id: "same".to_string(),
                    system_prompt: "two".to_string(),
                },
            ],
            credential_env: "OPENROUTER_API_KEY".to_string(),
            max_output_units: None,
            temperature: None,
            harness: None,
            tool_allowlist: Vec::new(),
            request_timeout_seconds: None,
        };
        let prompt_spec = EvalSpec {
            schema_version: EVAL_SPEC_SCHEMA.to_string(),
            id: "variants".to_string(),
            title: None,
            context: None,
            task: "prompt".to_string(),
            inputs: String::new(),
            outputs: String::new(),
            fixtures: Vec::new(),
            graders: GraderManifest {
                graders: vec![Grader {
                    id: "deterministic".to_string(),
                    kind: GraderKind::Deterministic,
                }],
            },
            baselines: Vec::new(),
            aggregation: AggregationMethod::Proportion,
            uncertainty: UncertaintyRule::default(),
            decision: String::new(),
            min_effect_of_interest: None,
            runner: Some(RunnerSpec {
                kind: RunnerKind::PromptBenchmark,
                corpus: CorpusSpec::PromptBenchmark {
                    config: config.clone(),
                    tasks: Vec::new(),
                },
            }),
        };
        assert!(matches!(
            prompt_spec.validate_prompt_variants(),
            Err(PromptVariantError::DuplicateId(_))
        ));
        config.prompt_variants[1].id = "other".to_string();
        config.prompt_variants[1].system_prompt = config.prompt_variants[0].system_prompt.clone();
        let duplicate_prompt_spec = EvalSpec {
            runner: Some(RunnerSpec {
                kind: RunnerKind::PromptBenchmark,
                corpus: CorpusSpec::PromptBenchmark {
                    config: config.clone(),
                    tasks: Vec::new(),
                },
            }),
            ..prompt_spec.clone()
        };
        assert!(matches!(
            duplicate_prompt_spec.validate_prompt_variants(),
            Err(PromptVariantError::DuplicateSystemPrompt(_, _))
        ));
        config.prompt_variants[0].id = "all".to_string();
        let reserved_spec = EvalSpec {
            runner: Some(RunnerSpec {
                kind: RunnerKind::PromptBenchmark,
                corpus: CorpusSpec::PromptBenchmark {
                    config: config.clone(),
                    tasks: Vec::new(),
                },
            }),
            ..prompt_spec.clone()
        };
        assert!(matches!(
            reserved_spec.validate_prompt_variants(),
            Err(PromptVariantError::ReservedId)
        ));
        config.prompt_variants[0].id.clear();
        let unsupported_config = config.clone();
        let empty_spec = EvalSpec {
            runner: Some(RunnerSpec {
                kind: RunnerKind::PromptBenchmark,
                corpus: CorpusSpec::PromptBenchmark {
                    config,
                    tasks: Vec::new(),
                },
            }),
            ..prompt_spec.clone()
        };
        assert!(matches!(
            empty_spec.validate_prompt_variants(),
            Err(PromptVariantError::EmptyId)
        ));
        let unsupported = EvalSpec {
            runner: Some(RunnerSpec {
                kind: RunnerKind::KeyRecall,
                corpus: CorpusSpec::PromptBenchmark {
                    config: unsupported_config,
                    tasks: Vec::new(),
                },
            }),
            ..empty_spec
        };
        assert!(matches!(
            unsupported.validate_prompt_variants(),
            Err(PromptVariantError::UnsupportedRunner(RunnerKind::KeyRecall))
        ));
    }

    #[test]
    fn harbor_tasks_corpus_round_trips() {
        let corpus = CorpusSpec::HarborTasks {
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
                task_id: "crucible-smoke".to_string(),
                task_dir: "../harbor-tasks/crucible-smoke".to_string(),
            }],
        };
        let json = serde_json::to_string(&corpus).unwrap();
        assert!(
            json.contains(r#""source":"harbor_tasks""#),
            "corpus source is stable: {json}"
        );
        assert!(
            !json.contains("model")
                && !json.contains("job_timeout_ms")
                && !json.contains("agent_import_path"),
            "absent optional fields are omitted, not written as null: {json}"
        );
        let back: CorpusSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, corpus);
    }

    #[test]
    fn harbor_run_config_round_trips_model_and_timeout() {
        let config = HarborRunConfig {
            agent: "claude-code".to_string(),
            agent_import_path: Some("omp_harbor_agent:OmpLocal".to_string()),
            model: Some("anthropic/claude-opus-4".to_string()),
            job_timeout_ms: Some(120_000),
            resource_envelope: Some(ResourceEnvelope {
                cpu_millicores: Some(2000),
                memory_mb: Some(4096),
                headroom_percent: Some(50),
            }),
            agent_kwargs: BTreeMap::from([
                ("composition".to_string(), "controlled_raw".to_string()),
                ("thinking".to_string(), "high".to_string()),
            ]),
            agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(
            json.contains(r#""model":"anthropic/claude-opus-4""#),
            "{json}"
        );
        assert!(json.contains(r#""job_timeout_ms":120000"#), "{json}");
        assert!(
            json.contains(r#""agent_import_path":"omp_harbor_agent:OmpLocal""#),
            "{json}"
        );
        assert!(json.contains(r#""cpu_millicores":2000"#), "{json}");
        assert!(json.contains(r#""memory_mb":4096"#), "{json}");
        assert!(json.contains(r#""headroom_percent":50"#), "{json}");
        assert!(
            json.contains(r#""agent_kwargs":{"composition":"controlled_raw","thinking":"high"}"#),
            "{json}"
        );
        assert!(
            json.contains(r#""agent_allowed_hosts":["mint.tail5f5eb4.ts.net"]"#),
            "{json}"
        );
        let back: HarborRunConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn harbor_run_config_without_model_or_timeout_deserializes_with_defaults() {
        let json = r#"{"agent": "oracle"}"#;
        let config: HarborRunConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.model, None);
        assert_eq!(config.job_timeout_ms, None);
        assert_eq!(config.resource_envelope, None);
        assert_eq!(config.agent_import_path, None);
    }
    #[test]
    fn harbor_run_config_rejects_duplicate_agent_kwargs() {
        let error = serde_json::from_str::<HarborRunConfig>(
            r#"{"agent":"omp","agent_kwargs":{"thinking":"high","thinking":"low"}}"#,
        )
        .expect_err("duplicate agent kwargs must be rejected during schema parsing");
        assert!(error.to_string().contains("duplicate"), "{error}");
    }

    #[test]
    fn harbor_task_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&RunnerKind::HarborTask).unwrap(),
            "\"harbor_task\""
        );
        let k: RunnerKind = serde_json::from_str("\"harbor_task\"").unwrap();
        assert_eq!(k, RunnerKind::HarborTask);
    }

    #[test]
    fn agentic_judge_config_round_trips_harness_and_tool_allowlist() {
        let config = AgenticJudgeConfig {
            provider: ModelProvider::OpenRouter,
            model: "anthropic/claude-opus-4".to_string(),
            judge_prompt: "Grade it.".to_string(),
            credential_env: "OPENROUTER_API_KEY".to_string(),
            temperature: None,
            generator_model: None,
            harness: Some("codex".to_string()),
            tool_allowlist: vec!["apply_patch".to_string()],
            format_sensitivity_check: true,
            previous_evidence_path: None,
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains(r#""harness":"codex""#), "{json}");
        assert!(
            json.contains(r#""tool_allowlist":["apply_patch"]"#),
            "{json}"
        );
        assert!(
            json.contains(r#""format_sensitivity_check":true"#),
            "{json}"
        );
        let back: AgenticJudgeConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn agentic_judge_config_format_sensitivity_check_defaults_to_false() {
        let json = r#"{
            "provider": "open_router",
            "model": "test/judge",
            "judge_prompt": "Grade it."
        }"#;
        let config: AgenticJudgeConfig = serde_json::from_str(json).unwrap();
        assert!(
            !config.format_sensitivity_check,
            "an omitted format_sensitivity_check must default to false (opt-in, not automatic)"
        );
    }

    #[test]
    fn aggregate_omits_paired_delta_when_absent() {
        let agg = Aggregate {
            score: 0.8,
            ci: (0.49, 0.94),
            paired_delta: None,
        };
        let json = serde_json::to_string(&agg).unwrap();
        // The CI is a JSON array; the absent paired delta is skipped entirely.
        assert_eq!(json, r#"{"score":0.8,"ci":[0.49,0.94]}"#);
        let back: Aggregate = serde_json::from_str(&json).unwrap();
        assert_eq!(agg, back);
    }

    #[test]
    fn aggregate_records_paired_delta_verdict() {
        let agg = Aggregate {
            score: 0.8,
            ci: (0.49, 0.94),
            paired_delta: Some(PairedDelta {
                delta: 0.1,
                p_value: 0.0215,
                verdict: DeltaVerdict::Signal,
            }),
        };
        let json = serde_json::to_string(&agg).unwrap();
        assert!(
            json.contains(r#""verdict":"signal""#),
            "verdict not recorded: {json}"
        );
        let back: Aggregate = serde_json::from_str(&json).unwrap();
        assert_eq!(agg, back);
        assert_eq!(back.paired_delta.unwrap().verdict, DeltaVerdict::Signal);
    }

    #[test]
    fn non_finite_score_or_interval_is_refused() {
        // A non-finite score or CI bound would serialize to a JSON null that
        // fails to read back as f64; serialization must error instead.
        let base = Aggregate {
            score: 0.8,
            ci: (0.49, 0.94),
            paired_delta: None,
        };
        let mut bad_score = base;
        bad_score.score = f64::NAN;
        assert!(
            serde_json::to_string(&bad_score).is_err(),
            "a NaN score must not serialize to a non-round-tripping null"
        );
        let mut bad_ci = base;
        bad_ci.ci = (0.49, f64::INFINITY);
        assert!(
            serde_json::to_string(&bad_ci).is_err(),
            "a non-finite CI bound must not serialize"
        );
        // A non-finite paired-delta p-value is refused too.
        let bad_delta = Aggregate {
            score: 0.8,
            ci: (0.49, 0.94),
            paired_delta: Some(PairedDelta {
                delta: 0.1,
                p_value: f64::NAN,
                verdict: DeltaVerdict::Signal,
            }),
        };
        assert!(serde_json::to_string(&bad_delta).is_err());
    }

    #[test]
    fn unknown_spec_schema_version_is_rejected() {
        let json = r#"{"schema_version":"crucible.eval_spec.v999","task":"code-review"}"#;
        let err = serde_json::from_str::<EvalSpec>(json).unwrap_err();
        assert!(
            err.to_string().contains("schema_version"),
            "error should name the bad schema_version: {err}"
        );
    }
}
