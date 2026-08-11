use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::CAS_SCHEME;
/// A definition normalized independently of Runner Exchange or Harbor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedDefinition {
    pub eval_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub definition: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
}

/// A requested model/harness treatment, with its canonical request payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestedTreatment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<String>,
    pub requested: Value,
}

/// Stable identity supplied before provider work starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptIdentity {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub source: String,
    pub benchmark_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// Registration input used by adapters and the manifest importer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRegistration {
    pub identity: AttemptIdentity,
    pub definition: NormalizedDefinition,
    pub treatment: RequestedTreatment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_envelope: Option<Value>,
}

/// Normalized score fields stored on a terminal attempt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScoreFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upper: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_method: Option<String>,
}

/// Normalized usage fields stored on a terminal attempt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

/// One source artifact to ingest into the CAS before terminal commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPath {
    pub kind: String,
    pub path: PathBuf,
    #[serde(default, alias = "sha256", skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default = "default_required")]
    pub required: bool,
}

fn default_required() -> bool {
    true
}

/// Terminal outcome supplied by an adapter after provider work.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalOutcome {
    status: String,
    outcome: String,
    quality_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_composition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_calibration_status: Option<String>,
    #[serde(default)]
    score: ScoreFields,
    #[serde(default)]
    pub usage: UsageFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_envelope: Option<Value>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactPath>,
    #[serde(default)]
    pub missing_artifacts: Vec<MissingArtifact>,
}

#[derive(Deserialize)]
struct UncheckedTerminalOutcome {
    status: String,
    outcome: String,
    quality_eligible: bool,
    #[serde(default)]
    failure_class: Option<String>,
    #[serde(default)]
    failure_code: Option<String>,
    #[serde(default)]
    retryable: Option<bool>,
    #[serde(default)]
    observed_model_provider: Option<String>,
    #[serde(default)]
    observed_model_name: Option<String>,
    #[serde(default)]
    observed_reasoning_effort: Option<String>,
    #[serde(default)]
    observed_harness_name: Option<String>,
    #[serde(default)]
    observed_harness_version: Option<String>,
    #[serde(default)]
    observed_composition: Option<String>,
    #[serde(default)]
    judge_calibration_status: Option<String>,
    #[serde(default)]
    score: ScoreFields,
    #[serde(default)]
    usage: UsageFields,
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    finished_at: Option<String>,
    #[serde(default)]
    result_envelope: Option<Value>,
    #[serde(default)]
    artifacts: Vec<ArtifactPath>,
    #[serde(default)]
    missing_artifacts: Vec<MissingArtifact>,
}

impl From<UncheckedTerminalOutcome> for TerminalOutcome {
    fn from(outcome: UncheckedTerminalOutcome) -> Self {
        Self {
            status: outcome.status,
            outcome: outcome.outcome,
            quality_eligible: outcome.quality_eligible,
            failure_class: outcome.failure_class,
            failure_code: outcome.failure_code,
            retryable: outcome.retryable,
            observed_model_provider: outcome.observed_model_provider,
            observed_model_name: outcome.observed_model_name,
            observed_reasoning_effort: outcome.observed_reasoning_effort,
            observed_harness_name: outcome.observed_harness_name,
            observed_harness_version: outcome.observed_harness_version,
            observed_composition: outcome.observed_composition,
            judge_calibration_status: outcome.judge_calibration_status,
            score: outcome.score,
            usage: outcome.usage,
            decision: outcome.decision,
            started_at: outcome.started_at,
            finished_at: outcome.finished_at,
            result_envelope: outcome.result_envelope,
            artifacts: outcome.artifacts,
            missing_artifacts: outcome.missing_artifacts,
        }
    }
}

impl<'de> Deserialize<'de> for TerminalOutcome {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let outcome = Self::from(UncheckedTerminalOutcome::deserialize(deserializer)?);
        validate_terminal(&outcome).map_err(serde::de::Error::custom)?;
        Ok(outcome)
    }
}

impl TerminalOutcome {
    fn new(
        status: &str,
        outcome: &str,
        quality_eligible: bool,
        failure_class: Option<String>,
        failure_code: Option<String>,
        retryable: Option<bool>,
        score: ScoreFields,
    ) -> Self {
        Self {
            status: status.to_string(),
            outcome: outcome.to_string(),
            quality_eligible,
            failure_class,
            failure_code,
            retryable,
            observed_model_provider: None,
            observed_model_name: None,
            observed_reasoning_effort: None,
            observed_harness_name: None,
            observed_harness_version: None,
            observed_composition: None,
            judge_calibration_status: None,
            score,
            usage: UsageFields::default(),
            decision: None,
            started_at: None,
            finished_at: None,
            result_envelope: None,
            artifacts: Vec::new(),
            missing_artifacts: Vec::new(),
        }
    }

    fn completed_scored(outcome: &str, score: ScoreFields, quality_eligible: bool) -> Result<Self> {
        let outcome = Self::new(
            "completed",
            outcome,
            quality_eligible,
            None,
            None,
            None,
            score,
        );
        validate_terminal(&outcome)?;
        Ok(outcome)
    }

    pub(crate) fn completed_pass(score: ScoreFields, quality_eligible: bool) -> Result<Self> {
        Self::completed_scored("pass", score, quality_eligible)
    }

    pub(crate) fn completed_fail(score: ScoreFields, quality_eligible: bool) -> Result<Self> {
        Self::completed_scored("fail", score, quality_eligible)
    }

    pub(crate) fn completed_unknown() -> Self {
        Self::new(
            "completed",
            "unknown",
            false,
            None,
            None,
            None,
            ScoreFields::default(),
        )
    }

    fn failure(
        status: &str,
        failure_class: String,
        failure_code: String,
        retryable: Option<bool>,
    ) -> Result<Self> {
        let outcome = Self::new(
            status,
            "unknown",
            false,
            Some(failure_class),
            Some(failure_code),
            retryable,
            ScoreFields::default(),
        );
        validate_terminal(&outcome)?;
        Ok(outcome)
    }

    pub(crate) fn failed(
        failure_class: String,
        failure_code: String,
        retryable: Option<bool>,
    ) -> Result<Self> {
        Self::failure("failed", failure_class, failure_code, retryable)
    }

    pub(crate) fn invalid(
        failure_class: String,
        failure_code: String,
        retryable: Option<bool>,
    ) -> Result<Self> {
        Self::failure("invalid", failure_class, failure_code, retryable)
    }

    pub(crate) fn lost(
        failure_class: String,
        failure_code: String,
        retryable: Option<bool>,
    ) -> Result<Self> {
        Self::failure("lost", failure_class, failure_code, retryable)
    }

    pub(crate) fn status(&self) -> &str {
        &self.status
    }

    pub(crate) fn outcome(&self) -> &str {
        &self.outcome
    }

    pub(crate) fn quality_eligible(&self) -> bool {
        self.quality_eligible
    }

    pub(crate) fn failure_class(&self) -> Option<&str> {
        self.failure_class.as_deref()
    }

    pub(crate) fn failure_code(&self) -> Option<&str> {
        self.failure_code.as_deref()
    }

    pub(crate) fn retryable(&self) -> Option<bool> {
        self.retryable
    }

    pub(crate) fn score(&self) -> &ScoreFields {
        &self.score
    }
}

/// An optional artifact that was absent and recorded as provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingArtifact {
    pub kind: String,
    pub path: String,
    pub reason: String,
}

/// A row returned after registration and, for runner exchanges, execution claim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredAttempt {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub definition_digest: String,
    pub treatment_digest: String,
    pub status: String,
    /// True only for the transaction that owns provider execution.
    #[serde(default)]
    pub execution_claimed: bool,
}

/// A row returned after terminal finalization.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalizedAttempt {
    pub attempt_id: String,
    pub record_digest: String,
    pub status: String,
    pub outcome: String,
    pub reused: bool,
    pub artifacts: Vec<ArtifactReference>,
    pub missing_artifacts: Vec<MissingArtifact>,
}

/// A durable CAS object reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReference {
    pub kind: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub media_type: String,
    pub cas_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    pub required: bool,
}

/// Import manifest top-level object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptImportManifest {
    pub schema_version: String,
    #[serde(default)]
    pub definitions: Vec<NormalizedDefinition>,
    #[serde(default)]
    pub treatments: Vec<ManifestTreatment>,
    #[serde(default)]
    pub attempts: Vec<ManifestAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestTreatment {
    pub name: String,
    pub requested: Value,
}

/// Manifest attempt shape. The definition/treatment strings are local names or
/// already-computed digests; identity and terminal fields remain flat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestAttempt {
    #[serde(flatten)]
    pub identity: AttemptIdentity,
    pub definition: String,
    pub treatment: String,
    #[serde(flatten)]
    pub outcome: TerminalOutcome,
}

/// Portable query filters for `ledger list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttemptListFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_composition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_calibration_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_eligible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptSummary {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub record_digest: String,
    pub definition_digest: String,
    pub eval_id: String,
    pub treatment_digest: String,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub composition: Option<String>,
    pub observed_model: Option<String>,
    pub observed_harness: Option<String>,
    pub observed_composition: Option<String>,
    pub source: String,
    pub benchmark_id: String,
    pub task_id: Option<String>,
    pub status: String,
    pub outcome: String,
    pub quality_eligible: bool,
    pub failure_class: Option<String>,
    pub failure_code: Option<String>,
    pub retryable: Option<bool>,
    pub judge_calibration_status: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
    pub score: Option<f64>,
    pub cost_usd: Option<f64>,
    pub decision: Option<String>,
    pub source_repo: Option<String>,
    pub source_revision: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptList {
    pub schema_version: &'static str,
    pub db: String,
    pub filter: AttemptListFilter,
    pub attempts: Vec<AttemptSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptEvent {
    pub event_id: i64,
    pub sequence: i64,
    pub status: String,
    pub detail: Value,
    pub created_at_unix_ms: i64,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AttemptRecordEnvelope {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub source: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub definition_digest: String,
    pub treatment_digest: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub quality_eligible: Option<bool>,
    #[serde(default)]
    pub terminal: Option<TerminalOutcome>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactReference>,
}
#[derive(Debug, Clone, Serialize)]
pub struct AttemptDetail {
    pub schema_version: &'static str,
    pub db: String,
    pub attempt: AttemptSummary,
    pub definition: Value,
    pub requested_treatment: Value,
    pub observed_treatment: Value,
    pub record: Value,
    pub events: Vec<AttemptEvent>,
    pub artifacts: Vec<ArtifactReference>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub schema_version: &'static str,
    pub db: String,
    pub manifest: String,
    pub definitions: usize,
    pub treatments: usize,
    pub attempts: usize,
    pub imported: usize,
    pub reused: usize,
    pub artifacts: usize,
    pub missing_artifacts: Vec<MissingArtifact>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub schema_version: &'static str,
    pub db: String,
    pub artifacts_root: String,
    pub database_integrity: String,
    pub checked_artifacts: usize,
    pub missing_objects: Vec<String>,
    pub corrupt_objects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrupt_records: Vec<String>,
    pub orphan_objects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub foreign_key_violations: Vec<String>,
    pub ok: bool,
}
/// Add the ledger's forward-only tables to an existing run-store connection.
pub(crate) fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS eval_definitions (
             definition_digest TEXT PRIMARY KEY,
             eval_id TEXT NOT NULL,
             schema_version TEXT,
             definition_json TEXT NOT NULL,
             source_repo TEXT,
             source_revision TEXT,
             created_at_unix_ms INTEGER NOT NULL,
             UNIQUE (eval_id, definition_digest)
         );
         CREATE TABLE IF NOT EXISTS eval_treatments (
             treatment_digest TEXT PRIMARY KEY,
             model_provider TEXT,
             model_name TEXT,
             reasoning_effort TEXT,
             harness_name TEXT,
             harness_version TEXT,
             composition TEXT,
             requested_json TEXT NOT NULL,
             created_at_unix_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS eval_attempts (
             attempt_id TEXT PRIMARY KEY,
             idempotency_key TEXT NOT NULL UNIQUE,
             record_digest TEXT NOT NULL,
             definition_digest TEXT NOT NULL REFERENCES eval_definitions(definition_digest),
             treatment_digest TEXT NOT NULL REFERENCES eval_treatments(treatment_digest),
             source TEXT NOT NULL,
             benchmark_id TEXT NOT NULL,
             task_id TEXT,
             status TEXT NOT NULL CHECK(status IN ('registered','completed','failed','invalid','cancelled','lost')),
             outcome TEXT NOT NULL CHECK(outcome IN ('pass','fail','unknown')),
             quality_eligible INTEGER NOT NULL,
             failure_class TEXT,
             failure_code TEXT,
             retryable INTEGER,
             observed_model_provider TEXT,
             observed_model_name TEXT,
             observed_reasoning_effort TEXT,
             observed_harness_name TEXT,
             observed_harness_version TEXT,
             observed_composition TEXT,
             score_metric TEXT,
             successes INTEGER,
             sample_size INTEGER,
             point REAL,
             lower REAL,
             upper REAL,
             confidence REAL,
             interval_method TEXT,
             input_tokens INTEGER,
             cache_tokens INTEGER,
             output_tokens INTEGER,
             cost_usd REAL,
             latency_ms INTEGER,
             decision TEXT,
             started_at TEXT,
             finished_at TEXT,
             record_json TEXT NOT NULL,
             created_at_unix_ms INTEGER NOT NULL,
             updated_at_unix_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS eval_attempt_events (
             event_id INTEGER PRIMARY KEY AUTOINCREMENT,
             attempt_id TEXT NOT NULL REFERENCES eval_attempts(attempt_id),
             sequence INTEGER NOT NULL,
             status TEXT NOT NULL,
             detail_json TEXT NOT NULL,
             created_at_unix_ms INTEGER NOT NULL,
             UNIQUE(attempt_id, sequence)
         );
         CREATE TABLE IF NOT EXISTS eval_artifacts (
             sha256 TEXT PRIMARY KEY,
             size_bytes INTEGER NOT NULL,
             media_type TEXT NOT NULL,
             cas_uri TEXT NOT NULL UNIQUE,
             created_at_unix_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS eval_attempt_artifacts (
             attempt_id TEXT NOT NULL REFERENCES eval_attempts(attempt_id),
             kind TEXT NOT NULL,
             sha256 TEXT NOT NULL REFERENCES eval_artifacts(sha256),
             source_name TEXT,
             required INTEGER NOT NULL,
             PRIMARY KEY(attempt_id, kind, sha256)
         );
         CREATE INDEX IF NOT EXISTS idx_eval_attempts_benchmark
             ON eval_attempts(benchmark_id, created_at_unix_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_eval_attempts_definition
             ON eval_attempts(definition_digest, created_at_unix_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_eval_attempts_status
             ON eval_attempts(status, created_at_unix_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_eval_attempt_events_attempt
             ON eval_attempt_events(attempt_id, sequence);
         CREATE INDEX IF NOT EXISTS idx_eval_attempt_artifacts_sha
             ON eval_attempt_artifacts(sha256);
        ",
    )
    .context("initializing durable eval-ledger schema")?;
    Ok(())
}
fn redact_credential_references(value: Value) -> Value {
    match value {
        Value::Array(references) => Value::Array(
            references
                .into_iter()
                .map(|reference| match reference {
                    Value::String(reference)
                        if crucible_core::runner_exchange::is_credential_reference(&reference) =>
                    {
                        Value::String(reference)
                    }
                    _ => Value::String("[REDACTED]".to_string()),
                })
                .collect(),
        ),
        _ => Value::String("[REDACTED]".to_string()),
    }
}

fn normalized_value(value: Value, redact_sensitive: bool) -> Value {
    match value {
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| normalized_value(value, redact_sensitive))
                .collect(),
        ),
        Value::Object(values) => {
            let mut sorted = BTreeMap::new();
            for (key, value) in values {
                let value = if redact_sensitive && key == "credential_refs" {
                    redact_credential_references(value)
                } else if redact_sensitive && sensitive_key(&key) {
                    Value::String("[REDACTED]".to_string())
                } else {
                    normalized_value(value, redact_sensitive)
                };
                sorted.insert(key, value);
            }
            Value::Object(sorted.into_iter().collect())
        }
        other => other,
    }
}

pub(super) fn canonical_value(value: Value) -> Value {
    normalized_value(value, false)
}

pub(super) fn sensitive_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .map(|character| match character {
            '-' | ' ' => '_',
            character => character.to_ascii_lowercase(),
        })
        .collect::<String>();
    let compact = normalized.replace('_', "");
    let parts = normalized.split('_').collect::<Vec<_>>();
    matches!(
        compact.as_str(),
        "apikey"
            | "authorization"
            | "accesstoken"
            | "authtoken"
            | "clientsecret"
            | "privatekey"
            | "credential"
            | "credentials"
            | "credentialvalue"
            | "secretvalue"
            | "apikeyvalue"
            | "tokenvalue"
            | "passwordvalue"
            | "authorizationvalue"
            | "accesskey"
            | "secretkey"
            | "cookie"
            | "cookies"
            | "password"
            | "secret"
            | "token"
    ) || parts.ends_with(&["api", "key"])
        || parts.ends_with(&["access", "token"])
        || parts.ends_with(&["auth", "token"])
        || parts.ends_with(&["client", "secret"])
        || parts.ends_with(&["private", "key"])
        || parts.ends_with(&["credential", "value"])
        || parts.ends_with(&["secret", "value"])
        || parts.ends_with(&["api", "key", "value"])
        || parts.ends_with(&["token", "value"])
        || parts.ends_with(&["password", "value"])
        || parts.ends_with(&["authorization", "value"])
        || parts.ends_with(&["access", "key"])
        || parts.ends_with(&["secret", "key"])
}

pub(crate) fn canonical_json(value: &Value, label: &str) -> Result<(Value, String)> {
    let value = normalized_value(value.clone(), true);
    let bytes = serde_json::to_vec(&value).with_context(|| format!("serializing {label}"))?;
    Ok((value, format!("sha256:{:x}", Sha256::digest(bytes))))
}

pub(super) fn canonical_digest(value: &Value, label: &str) -> Result<String> {
    Ok(canonical_json(value, label)?.1)
}

pub(super) fn normalize_digest(raw: &str, label: &str) -> Result<String> {
    let bare = raw.strip_prefix("sha256:").unwrap_or(raw);
    if bare.len() != 64 || !bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{label} must be a 64-character SHA-256 digest")
    }
    Ok(bare.to_ascii_lowercase())
}

pub(super) fn digest_uri(hex: &str) -> String {
    format!("{CAS_SCHEME}{hex}")
}

pub(super) fn i64_from_u64(value: Option<u64>, field: &str) -> Result<Option<i64>> {
    value
        .map(|value| i64::try_from(value).with_context(|| format!("{field} exceeds i64")))
        .transpose()
}

pub(super) fn bool_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

pub(super) fn parse_json(raw: &str, field: &str) -> Result<Value> {
    serde_json::from_str(raw).with_context(|| format!("parsing {field} JSON"))
}

pub(super) fn validate_identity(identity: &AttemptIdentity) -> Result<()> {
    for (field, value) in [
        ("attempt_id", identity.attempt_id.as_str()),
        ("idempotency_key", identity.idempotency_key.as_str()),
        ("source", identity.source.as_str()),
        ("benchmark_id", identity.benchmark_id.as_str()),
    ] {
        if value.trim().is_empty() {
            bail!("{field} must not be empty")
        }
    }
    Ok(())
}

pub(crate) fn is_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "invalid" | "cancelled" | "lost"
    )
}

pub(super) fn validate_terminal(outcome: &TerminalOutcome) -> Result<()> {
    if !is_terminal_status(outcome.status.as_str()) {
        bail!("terminal status {:?} is not allowed", outcome.status)
    }
    if !matches!(outcome.outcome.as_str(), "pass" | "fail" | "unknown") {
        bail!("terminal outcome {:?} is not allowed", outcome.outcome)
    }
    let non_completed = outcome.status != "completed";
    let has_text = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let has_failure = outcome.failure_class.is_some()
        || outcome.failure_code.is_some()
        || outcome.retryable.is_some();
    if non_completed && (!has_text(&outcome.failure_class) || !has_text(&outcome.failure_code)) {
        bail!("non-completed attempts require failure class and code")
    }
    if non_completed && outcome.outcome != "unknown" {
        bail!("non-completed attempts must have outcome unknown")
    }
    if !non_completed && has_failure {
        bail!("failure metadata is incompatible with completed attempts")
    }
    let score = &outcome.score;
    let has_score = score.metric.is_some()
        || score.successes.is_some()
        || score.sample_size.is_some()
        || score.point.is_some()
        || score.lower.is_some()
        || score.upper.is_some()
        || score.confidence.is_some()
        || score.interval_method.is_some();
    if outcome.quality_eligible
        && (non_completed
            || outcome.outcome == "unknown"
            || score.sample_size.unwrap_or(0) == 0
            || score.point.is_none())
    {
        bail!("quality-eligible attempts require a completed scored outcome")
    }
    if non_completed && has_score {
        bail!("non-completed attempts must not carry score fields")
    }
    if outcome.outcome == "unknown" && has_score {
        bail!("unknown outcomes must not carry score fields")
    }
    if outcome.outcome != "unknown"
        && (score.sample_size.unwrap_or(0) == 0 || score.point.is_none())
    {
        bail!("pass and fail outcomes require a positive sample_size and point")
    }
    if score.successes.is_some() != score.sample_size.is_some() {
        bail!("score successes and sample_size must be provided together")
    }
    if let (Some(successes), Some(sample_size)) = (score.successes, score.sample_size) {
        if successes > sample_size {
            bail!("score successes must not exceed sample size")
        }
        if sample_size == 0 && (successes != 0 || score.point.is_some()) {
            bail!("zero-sized scores cannot carry successes or a point")
        }
        if sample_size > 0 && score.point.is_none() {
            bail!("scored attempts require a point when sample_size is positive")
        }
    }
    if score.point.is_some() && score.sample_size.is_none() {
        bail!("score point requires sample_size")
    }
    for (field, value) in [
        ("score point", score.point),
        ("score lower", score.lower),
        ("score upper", score.upper),
        ("score confidence", score.confidence),
        ("cost_usd", outcome.usage.cost_usd),
    ] {
        if value.is_some_and(|value| !value.is_finite()) {
            bail!("{field} must be finite")
        }
    }
    for (field, value) in [
        ("score point", score.point),
        ("score lower", score.lower),
        ("score upper", score.upper),
    ] {
        if value.is_some_and(|value| !(0.0..=1.0).contains(&value)) {
            bail!("{field} must be between zero and one")
        }
    }
    if outcome.usage.cost_usd.is_some_and(|value| value < 0.0) {
        bail!("cost_usd must not be negative")
    }
    if score.lower.is_some() != score.upper.is_some() {
        bail!("score interval bounds must be provided together")
    }
    if let (Some(lower), Some(upper)) = (score.lower, score.upper) {
        if lower > upper {
            bail!("score interval lower bound must not exceed upper bound")
        }
        if score
            .point
            .is_some_and(|point| point < lower || point > upper)
        {
            bail!("score point must be inside its interval")
        }
    }
    let has_interval = score.lower.is_some()
        || score.upper.is_some()
        || score.confidence.is_some()
        || score.interval_method.is_some();
    if has_interval
        && (score.lower.is_none()
            || score.upper.is_none()
            || score.confidence.is_none()
            || score.interval_method.as_deref().is_none_or(str::is_empty))
    {
        bail!("score interval requires bounds, confidence, and method")
    }
    if score
        .confidence
        .is_some_and(|value| !(0.0..=1.0).contains(&value))
    {
        bail!("score confidence must be between zero and one")
    }
    if let Some(status) = outcome.judge_calibration_status.as_deref() {
        if !matches!(status, "unlocked" | "locked" | "missing") {
            bail!("judge calibration status {status:?} is not allowed")
        }
    }
    Ok(())
}
pub(super) fn definition_material(definition: &NormalizedDefinition) -> Result<(String, Value)> {
    if definition.eval_id.trim().is_empty() {
        bail!("definition eval_id must not be empty")
    }
    let identity = serde_json::json!({
        "eval_id": definition.eval_id,
        "schema_version": definition.schema_version,
        "definition": definition.definition,
        "source_repo": definition.source_repo,
        "source_revision": definition.source_revision,
    });
    let (identity, digest) = canonical_json(&identity, "definition identity")?;
    let stored = identity
        .get("definition")
        .cloned()
        .context("definition identity is missing its definition payload")?;
    Ok((digest, stored))
}

pub(super) fn treatment_material(treatment: &RequestedTreatment) -> Result<(String, Value)> {
    let identity = serde_json::json!({
        "model_provider": treatment.model_provider,
        "model_name": treatment.model_name,
        "reasoning_effort": treatment.reasoning_effort,
        "harness_name": treatment.harness_name,
        "harness_version": treatment.harness_version,
        "composition": treatment.composition,
        "requested": treatment.requested,
    });
    let (identity, digest) = canonical_json(&identity, "treatment identity")?;
    let stored = identity
        .get("requested")
        .cloned()
        .context("treatment identity is missing its requested payload")?;
    Ok((digest, stored))
}

#[cfg(test)]
mod tests;
