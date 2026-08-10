//! Durable, normalized eval-attempt ledger layered on the existing run-store database.
//!
//! This module owns immutable definitions and treatments, append-only attempt
//! events, content-addressed evidence, portable queries, and SQLite-safe
//! backup/restore. It deliberately knows nothing about any one runner.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: &str = "crucible.eval_ledger.v1";
const IMPORT_SCHEMA: &str = "crucible.attempt_import.v1";
const BACKUP_SCHEMA: &str = "crucible.eval_ledger_backup.v1";
const CAS_SCHEME: &str = "cas://sha256/";
static CAS_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

type DefinitionRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);
type TreatmentRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);
type AttemptRegistrationRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);
type TerminalAttemptRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TerminalOutcome {
    pub status: String,
    pub outcome: String,
    pub quality_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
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
    pub score: ScoreFields,
    #[serde(default)]
    pub usage: UsageFields,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactPath>,
    #[serde(default)]
    pub missing_artifacts: Vec<MissingArtifact>,
}

/// An optional artifact that was absent and recorded as provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingArtifact {
    pub kind: String,
    pub path: String,
    pub reason: String,
}

/// A row returned after registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredAttempt {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub definition_digest: String,
    pub treatment_digest: String,
    pub status: String,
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
    pub definitions: Vec<ManifestDefinition>,
    #[serde(default)]
    pub treatments: Vec<ManifestTreatment>,
    #[serde(default)]
    pub attempts: Vec<ManifestAttempt>,
}

/// Manifest definitions use the normalized wire shape without a second type.
pub type ManifestDefinition = NormalizedDefinition;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestTreatment {
    pub name: String,
    pub requested: Value,
}

/// Manifest attempt shape. The definition/treatment strings are local names or
/// already-computed digests; all terminal fields remain runner-neutral.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestAttempt {
    pub attempt_id: String,
    pub idempotency_key: String,
    pub definition: String,
    pub treatment: String,
    pub source: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub status: String,
    pub outcome: String,
    pub quality_eligible: bool,
    #[serde(default)]
    pub failure_class: Option<String>,
    #[serde(default)]
    pub failure_code: Option<String>,
    #[serde(default)]
    pub retryable: Option<bool>,
    #[serde(default)]
    pub observed_model_provider: Option<String>,
    #[serde(default)]
    pub observed_model_name: Option<String>,
    #[serde(default)]
    pub observed_reasoning_effort: Option<String>,
    #[serde(default)]
    pub observed_harness_name: Option<String>,
    #[serde(default)]
    pub observed_harness_version: Option<String>,
    #[serde(default)]
    pub observed_composition: Option<String>,
    #[serde(default)]
    pub judge_calibration_status: Option<String>,
    #[serde(default)]
    pub score: ScoreFields,
    #[serde(default)]
    pub usage: UsageFields,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<ManifestArtifact>,
    #[serde(default)]
    pub missing_artifacts: Vec<MissingArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestArtifact {
    pub kind: String,
    pub path: PathBuf,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub media_type: Option<String>,
    #[serde(default = "default_required")]
    pub required: bool,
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
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<String>,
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
    pub orphan_objects: Vec<String>,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupDatabase {
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupArtifact {
    sha256: String,
    size_bytes: u64,
    media_type: String,
    cas_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    schema_version: String,
    database: BackupDatabase,
    artifacts: Vec<BackupArtifact>,
    manifest_digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupReport {
    pub schema_version: &'static str,
    pub backup: String,
    pub database_sha256: String,
    pub artifacts: usize,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub schema_version: &'static str,
    pub backup: String,
    pub db: String,
    pub artifacts_root: String,
    pub attempts: usize,
    pub artifacts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportDisposition {
    Imported,
    Reused,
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

fn now_ms() -> Result<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before Unix epoch")?;
    i64::try_from(duration.as_millis()).context("clock value exceeds i64")
}

fn canonical_value(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonical_value).collect()),
        Value::Object(values) => {
            let mut sorted = BTreeMap::new();
            for (key, value) in values {
                sorted.insert(key, canonical_value(value));
            }
            let mut result = Map::new();
            for (key, value) in sorted {
                result.insert(key, value);
            }
            Value::Object(result)
        }
        other => other,
    }
}

fn sanitized_value(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(sanitized_value).collect()),
        Value::Object(values) => {
            let mut result = Map::new();
            for (key, value) in values {
                let sensitive = matches!(
                    key.to_ascii_lowercase().as_str(),
                    "api_key" | "apikey" | "authorization" | "access_token" | "password" | "secret"
                );
                result.insert(
                    key,
                    if sensitive {
                        Value::String("[REDACTED]".to_string())
                    } else {
                        sanitized_value(value)
                    },
                );
            }
            Value::Object(result)
        }
        other => other,
    }
}

fn canonical_json(value: &Value, label: &str) -> Result<(Value, String)> {
    let value = canonical_value(sanitized_value(value.clone()));
    let bytes = serde_json::to_vec(&value).with_context(|| format!("serializing {label}"))?;
    Ok((value, format!("sha256:{:x}", Sha256::digest(bytes))))
}

fn canonical_identity_digest(value: &Value, label: &str) -> Result<String> {
    let value = canonical_value(value.clone());
    let bytes = serde_json::to_vec(&value).with_context(|| format!("serializing {label}"))?;
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

fn canonical_digest(value: &Value, label: &str) -> Result<String> {
    Ok(canonical_json(value, label)?.1)
}

fn normalize_digest(raw: &str, label: &str) -> Result<String> {
    let bare = raw.strip_prefix("sha256:").unwrap_or(raw);
    if bare.len() != 64 || !bare.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("{label} must be a 64-character SHA-256 digest")
    }
    Ok(bare.to_ascii_lowercase())
}

fn digest_uri(hex: &str) -> String {
    format!("{CAS_SCHEME}{hex}")
}

fn i64_from_u64(value: Option<u64>, field: &str) -> Result<Option<i64>> {
    value
        .map(|value| i64::try_from(value).with_context(|| format!("{field} exceeds i64")))
        .transpose()
}

fn bool_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

fn parse_json(raw: &str, field: &str) -> Result<Value> {
    serde_json::from_str(raw).with_context(|| format!("parsing {field} JSON"))
}

fn validate_identity(identity: &AttemptIdentity) -> Result<()> {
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

fn validate_terminal(outcome: &TerminalOutcome) -> Result<()> {
    if !matches!(
        outcome.status.as_str(),
        "completed" | "failed" | "invalid" | "cancelled" | "lost"
    ) {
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
    if non_completed && (!has_text(&outcome.failure_class) || !has_text(&outcome.failure_code)) {
        bail!("non-completed attempts require failure class and code")
    }
    if non_completed && outcome.outcome != "unknown" {
        bail!("non-completed attempts must have outcome unknown")
    }
    if outcome.quality_eligible
        && (outcome.failure_class.is_some()
            || outcome.failure_code.is_some()
            || outcome.retryable.is_some())
    {
        bail!("failure metadata is incompatible with quality-eligible attempts")
    }
    let score = &outcome.score;
    if outcome.quality_eligible
        && (outcome.status != "completed"
            || outcome.outcome == "unknown"
            || score.sample_size.unwrap_or(0) == 0
            || score.point.is_none())
    {
        bail!("quality-eligible attempts require a completed scored outcome")
    }
    let has_score = score.metric.is_some()
        || score.successes.is_some()
        || score.sample_size.is_some()
        || score.point.is_some()
        || score.lower.is_some()
        || score.upper.is_some()
        || score.confidence.is_some()
        || score.interval_method.is_some();
    if non_completed && has_score {
        bail!("non-completed attempts must not carry score fields")
    }
    if outcome.outcome == "unknown" && has_score {
        bail!("unknown outcomes must not carry score fields")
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
fn definition_material(definition: &NormalizedDefinition) -> Result<(String, Value)> {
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
    let digest = canonical_identity_digest(&identity, "definition identity")?;
    let (stored, _) = canonical_json(&identity["definition"], "definition")?;
    Ok((digest, stored))
}

fn treatment_material(treatment: &RequestedTreatment) -> Result<(String, Value)> {
    let identity = serde_json::json!({
        "model_provider": treatment.model_provider,
        "model_name": treatment.model_name,
        "reasoning_effort": treatment.reasoning_effort,
        "harness_name": treatment.harness_name,
        "harness_version": treatment.harness_version,
        "composition": treatment.composition,
        "requested": treatment.requested,
    });
    let digest = canonical_identity_digest(&identity, "treatment identity")?;
    let (stored, _) = canonical_json(&identity["requested"], "requested treatment")?;
    Ok((digest, stored))
}

fn ensure_definition(
    tx: &Transaction<'_>,
    definition: &NormalizedDefinition,
    now: i64,
) -> Result<String> {
    let (digest, value) = definition_material(definition)?;
    let json = serde_json::to_string(&value).context("encoding definition JSON")?;
    let existing: Option<DefinitionRow> = tx
        .query_row(
            "SELECT eval_id, schema_version, source_repo, source_revision, definition_json
             FROM eval_definitions WHERE definition_digest = ?1",
            params![digest],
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
        .optional()?;
    if let Some((eval_id, schema_version, source_repo, source_revision, existing_json)) = existing {
        if eval_id != definition.eval_id
            || schema_version != definition.schema_version
            || source_repo != definition.source_repo
            || source_revision != definition.source_revision
            || existing_json != json
        {
            bail!("definition digest {digest} conflicts with immutable content")
        }
        return Ok(digest);
    }
    tx.execute(
        "INSERT INTO eval_definitions(
             definition_digest, eval_id, schema_version, definition_json,
             source_repo, source_revision, created_at_unix_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            digest,
            definition.eval_id,
            definition.schema_version,
            json,
            definition.source_repo,
            definition.source_revision,
            now
        ],
    )?;
    Ok(digest)
}

fn ensure_treatment(
    tx: &Transaction<'_>,
    treatment: &RequestedTreatment,
    now: i64,
) -> Result<String> {
    let (digest, value) = treatment_material(treatment)?;
    let json = serde_json::to_string(&value).context("encoding requested treatment JSON")?;
    let existing: Option<TreatmentRow> = tx
        .query_row(
            "SELECT model_provider, model_name, reasoning_effort, harness_name,
                    harness_version, composition, requested_json
             FROM eval_treatments WHERE treatment_digest = ?1",
            params![digest],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let fields = (
        treatment.model_provider.clone(),
        treatment.model_name.clone(),
        treatment.reasoning_effort.clone(),
        treatment.harness_name.clone(),
        treatment.harness_version.clone(),
        treatment.composition.clone(),
    );
    if let Some(existing) = existing {
        if existing.0 != fields.0
            || existing.1 != fields.1
            || existing.2 != fields.2
            || existing.3 != fields.3
            || existing.4 != fields.4
            || existing.5 != fields.5
            || existing.6 != json
        {
            bail!("treatment digest {digest} conflicts with immutable content")
        }
        return Ok(digest);
    }
    tx.execute(
        "INSERT INTO eval_treatments(
             treatment_digest, model_provider, model_name, reasoning_effort,
             harness_name, harness_version, composition, requested_json,
             created_at_unix_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            digest,
            treatment.model_provider,
            treatment.model_name,
            treatment.reasoning_effort,
            treatment.harness_name,
            treatment.harness_version,
            treatment.composition,
            json,
            now
        ],
    )?;
    Ok(digest)
}

fn registration_json(
    registration: &AttemptRegistration,
    definition_digest: &str,
    treatment_digest: &str,
) -> Result<(String, String)> {
    let value = serde_json::json!({
        "attempt_id": registration.identity.attempt_id,
        "idempotency_key": registration.identity.idempotency_key,
        "source": registration.identity.source,
        "benchmark_id": registration.identity.benchmark_id,
        "task_id": registration.identity.task_id,
        "definition_digest": definition_digest,
        "treatment_digest": treatment_digest,
        "status": "registered",
        "outcome": "unknown",
        "quality_eligible": false,
    });
    let (value, digest) = canonical_json(&value, "registration record")?;
    Ok((serde_json::to_string(&value)?, digest))
}

fn existing_attempt(
    tx: &Transaction<'_>,
    attempt_id: &str,
) -> Result<Option<AttemptRegistrationRow>> {
    Ok(tx
        .query_row(
            "SELECT attempt_id, idempotency_key, record_digest, definition_digest,
                    treatment_digest, status, source, benchmark_id, task_id
             FROM eval_attempts WHERE attempt_id = ?1",
            params![attempt_id],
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
                    row.get(8)?,
                ))
            },
        )
        .optional()?)
}

fn insert_registration_tx(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
    now: i64,
) -> Result<RegisteredAttempt> {
    validate_identity(&registration.identity)?;
    let definition_digest = ensure_definition(tx, &registration.definition, now)?;
    let treatment_digest = ensure_treatment(tx, &registration.treatment, now)?;
    let (record_json, record_digest) =
        registration_json(registration, &definition_digest, &treatment_digest)?;
    if let Some((
        attempt_id,
        key,
        existing_digest,
        existing_definition,
        existing_treatment,
        status,
        existing_source,
        existing_benchmark,
        existing_task,
    )) = existing_attempt(tx, &registration.identity.attempt_id)?
    {
        if key != registration.identity.idempotency_key
            || existing_definition != definition_digest
            || existing_treatment != treatment_digest
            || existing_source != registration.identity.source
            || existing_benchmark != registration.identity.benchmark_id
            || existing_task != registration.identity.task_id
        {
            bail!(
                "attempt {} conflicts with an existing identity",
                registration.identity.attempt_id
            )
        }
        if existing_digest != record_digest && status == "registered" {
            bail!(
                "attempt {} conflicts with existing registration",
                attempt_id
            )
        }
        return Ok(RegisteredAttempt {
            attempt_id,
            idempotency_key: key,
            definition_digest,
            treatment_digest,
            status,
        });
    }
    let existing_key: Option<String> = tx
        .query_row(
            "SELECT attempt_id FROM eval_attempts WHERE idempotency_key = ?1",
            params![registration.identity.idempotency_key],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing_key) = existing_key {
        bail!(
            "idempotency key {} already belongs to attempt {}",
            registration.identity.idempotency_key,
            existing_key
        )
    }
    tx.execute(
        "INSERT INTO eval_attempts(
             attempt_id, idempotency_key, record_digest, definition_digest,
             treatment_digest, source, benchmark_id, task_id, status, outcome,
             quality_eligible, record_json, created_at_unix_ms, updated_at_unix_ms
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'registered','unknown',0,?9,?10,?10)",
        params![
            registration.identity.attempt_id,
            registration.identity.idempotency_key,
            record_digest,
            definition_digest,
            treatment_digest,
            registration.identity.source,
            registration.identity.benchmark_id,
            registration.identity.task_id,
            record_json,
            now
        ],
    )?;
    tx.execute(
        "INSERT INTO eval_attempt_events(
             attempt_id, sequence, status, detail_json, created_at_unix_ms
         ) VALUES (?1,0,'registered',?2,?3)",
        params![
            registration.identity.attempt_id,
            serde_json::to_string(&serde_json::json!({
                "definition_digest": definition_digest,
                "treatment_digest": treatment_digest,
                "idempotency_key": registration.identity.idempotency_key,
            }))?,
            now
        ],
    )?;
    Ok(RegisteredAttempt {
        attempt_id: registration.identity.attempt_id.clone(),
        idempotency_key: registration.identity.idempotency_key.clone(),
        definition_digest,
        treatment_digest,
        status: "registered".to_string(),
    })
}

/// Register and commit an attempt before any provider work starts.
pub(crate) fn register_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
) -> Result<RegisteredAttempt> {
    let mut conn = super::open_initialized(db_path)?;
    let tx = conn.transaction().context("begin attempt registration")?;
    let registered = insert_registration_tx(&tx, registration, now_ms()?)?;
    tx.commit().context("commit attempt registration")?;
    Ok(registered)
}

fn dedupe_artifact_references(references: &[ArtifactReference]) -> Result<Vec<ArtifactReference>> {
    let mut unique = BTreeMap::<(String, String), ArtifactReference>::new();
    for reference in references {
        let key = (reference.kind.clone(), reference.sha256.clone());
        if let Some(existing) = unique.get_mut(&key) {
            if existing.size_bytes != reference.size_bytes
                || existing.media_type != reference.media_type
                || existing.cas_uri != reference.cas_uri
            {
                bail!(
                    "artifact {} of kind {} has conflicting duplicate metadata",
                    reference.sha256,
                    reference.kind
                )
            }
            existing.required |= reference.required;
            match (&existing.source_name, &reference.source_name) {
                (None, Some(_)) => existing.source_name = reference.source_name.clone(),
                (Some(current), Some(candidate)) if candidate < current => {
                    existing.source_name = Some(candidate.clone());
                }
                _ => {}
            }
        } else {
            unique.insert(key, reference.clone());
        }
    }
    Ok(unique.into_values().collect())
}

fn terminal_record_value(
    registration: &AttemptRegistration,
    definition_digest: &str,
    treatment_digest: &str,
    outcome: &TerminalOutcome,
    references: &[ArtifactReference],
) -> Result<(Value, String)> {
    let artifacts = references
        .iter()
        .map(|reference| {
            serde_json::json!({
                "kind": reference.kind,
                "sha256": reference.sha256,
                "size_bytes": reference.size_bytes,
                "media_type": reference.media_type,
                "cas_uri": reference.cas_uri,
                "source_name": reference.source_name,
                "required": reference.required,
            })
        })
        .collect::<Vec<_>>();
    let value = serde_json::json!({
        "attempt_id": registration.identity.attempt_id,
        "idempotency_key": registration.identity.idempotency_key,
        "source": registration.identity.source,
        "benchmark_id": registration.identity.benchmark_id,
        "task_id": registration.identity.task_id,
        "definition_digest": definition_digest,
        "treatment_digest": treatment_digest,
        "terminal": outcome,
        "artifacts": artifacts,
    });
    let (value, digest) = canonical_json(&value, "terminal record")?;
    Ok((value, digest))
}

fn insert_artifact_rows(
    tx: &Transaction<'_>,
    attempt_id: &str,
    references: &[ArtifactReference],
    now: i64,
) -> Result<()> {
    for reference in references {
        if reference.cas_uri != digest_uri(&reference.sha256) {
            bail!(
                "artifact {} URI does not match its digest",
                reference.sha256
            )
        }
        let size = i64::try_from(reference.size_bytes).context("artifact size exceeds i64")?;
        let existing: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
                params![reference.sha256],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((existing_size, existing_media, existing_uri)) = existing {
            if existing_size != size
                || existing_media != reference.media_type
                || existing_uri != reference.cas_uri
            {
                bail!(
                    "artifact {} conflicts with immutable metadata",
                    reference.sha256
                )
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO eval_artifacts(
                 sha256,size_bytes,media_type,cas_uri,created_at_unix_ms
             ) VALUES (?1,?2,?3,?4,?5)",
            params![
                reference.sha256,
                size,
                reference.media_type,
                reference.cas_uri,
                now
            ],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO eval_attempt_artifacts(
                 attempt_id, kind, sha256, source_name, required
             ) VALUES (?1,?2,?3,?4,?5)",
            params![
                attempt_id,
                reference.kind,
                reference.sha256,
                reference.source_name,
                bool_i64(reference.required)
            ],
        )?;
    }
    Ok(())
}

fn next_event_sequence(tx: &Transaction<'_>, attempt_id: &str) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT COALESCE(MAX(sequence), -1) + 1 FROM eval_attempt_events WHERE attempt_id = ?1",
        params![attempt_id],
        |row| row.get(0),
    )?)
}

fn terminal_update_tx(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    references: &[ArtifactReference],
    now: i64,
) -> Result<FinalizedAttempt> {
    let references = dedupe_artifact_references(references)?;
    validate_terminal(outcome)?;
    let (definition_digest, treatment_digest): (String, String) = tx.query_row(
        "SELECT definition_digest, treatment_digest FROM eval_attempts WHERE attempt_id = ?1",
        params![registration.identity.attempt_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let expected_definition = definition_material(&registration.definition)?.0;
    let expected_treatment = treatment_material(&registration.treatment)?.0;
    if expected_definition != definition_digest || expected_treatment != treatment_digest {
        bail!(
            "attempt {} terminal identity conflicts with registration",
            registration.identity.attempt_id
        )
    }
    let (record_value, record_digest) = terminal_record_value(
        registration,
        &definition_digest,
        &treatment_digest,
        outcome,
        &references,
    )?;
    let existing: Option<TerminalAttemptRow> = tx
        .query_row(
            "SELECT idempotency_key, record_digest, status, outcome,
                    source, benchmark_id, task_id
             FROM eval_attempts WHERE attempt_id = ?1",
            params![registration.identity.attempt_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        key,
        existing_digest,
        existing_status,
        existing_outcome,
        existing_source,
        existing_benchmark,
        existing_task,
    )) = existing
    else {
        bail!(
            "attempt {} is not registered",
            registration.identity.attempt_id
        )
    };
    if key != registration.identity.idempotency_key
        || existing_source != registration.identity.source
        || existing_benchmark != registration.identity.benchmark_id
        || existing_task != registration.identity.task_id
    {
        bail!(
            "attempt {} identity conflicts",
            registration.identity.attempt_id
        )
    }
    if matches!(
        existing_status.as_str(),
        "completed" | "failed" | "invalid" | "cancelled" | "lost"
    ) {
        if existing_digest == record_digest {
            return Ok(FinalizedAttempt {
                attempt_id: registration.identity.attempt_id.clone(),
                record_digest,
                status: existing_status,
                outcome: existing_outcome,
                reused: true,
                artifacts: references.to_vec(),
                missing_artifacts: outcome.missing_artifacts.clone(),
            });
        }
        bail!(
            "attempt {} terminal retry conflicts with immutable content",
            registration.identity.attempt_id
        )
    }
    if existing_status != "registered" {
        bail!(
            "attempt {} cannot transition from {}",
            registration.identity.attempt_id,
            existing_status
        )
    }
    insert_artifact_rows(tx, &registration.identity.attempt_id, &references, now)?;
    let score = &outcome.score;
    let usage = &outcome.usage;
    let fields = [
        i64_from_u64(score.successes, "successes")?,
        i64_from_u64(score.sample_size, "sample_size")?,
        i64_from_u64(usage.input_tokens, "input_tokens")?,
        i64_from_u64(usage.cache_tokens, "cache_tokens")?,
        i64_from_u64(usage.output_tokens, "output_tokens")?,
        i64_from_u64(usage.latency_ms, "latency_ms")?,
    ];
    let record_json = serde_json::to_string(&record_value)?;
    tx.execute(
        "UPDATE eval_attempts SET
             record_digest=?1, status=?2, outcome=?3, quality_eligible=?4,
             failure_class=?5, failure_code=?6, retryable=?7,
             observed_model_provider=?8, observed_model_name=?9,
             observed_reasoning_effort=?10, observed_harness_name=?11,
             observed_harness_version=?12, observed_composition=?13,
             score_metric=?14, successes=?15, sample_size=?16, point=?17,
             lower=?18, upper=?19, confidence=?20, interval_method=?21,
             input_tokens=?22, cache_tokens=?23, output_tokens=?24,
             cost_usd=?25, latency_ms=?26, decision=?27, started_at=?28,
             finished_at=?29, record_json=?30, updated_at_unix_ms=?31
         WHERE attempt_id=?32",
        params![
            record_digest,
            outcome.status,
            outcome.outcome,
            bool_i64(outcome.quality_eligible),
            outcome.failure_class,
            outcome.failure_code,
            outcome.retryable.map(bool_i64),
            outcome.observed_model_provider,
            outcome.observed_model_name,
            outcome.observed_reasoning_effort,
            outcome.observed_harness_name,
            outcome.observed_harness_version,
            outcome.observed_composition,
            score.metric,
            fields[0],
            fields[1],
            score.point,
            score.lower,
            score.upper,
            score.confidence,
            score.interval_method,
            fields[2],
            fields[3],
            fields[4],
            usage.cost_usd,
            fields[5],
            outcome.decision,
            outcome.started_at,
            outcome.finished_at,
            record_json,
            now,
            registration.identity.attempt_id,
        ],
    )?;
    let sequence = next_event_sequence(tx, &registration.identity.attempt_id)?;
    tx.execute(
        "INSERT INTO eval_attempt_events(
             attempt_id, sequence, status, detail_json, created_at_unix_ms
         ) VALUES (?1,?2,?3,?4,?5)",
        params![
            registration.identity.attempt_id,
            sequence,
            outcome.status,
            serde_json::to_string(&serde_json::json!({
                "record_digest": record_digest,
                "outcome": outcome.outcome,
                "quality_eligible": outcome.quality_eligible,
            }))?,
            now
        ],
    )?;
    Ok(FinalizedAttempt {
        attempt_id: registration.identity.attempt_id.clone(),
        record_digest,
        status: outcome.status.clone(),
        outcome: outcome.outcome.clone(),
        reused: false,
        artifacts: references.to_vec(),
        missing_artifacts: outcome.missing_artifacts.clone(),
    })
}

fn validate_relative_path(path: &Path, field: &str) -> Result<()> {
    if path.is_absolute() {
        bail!("{field} must be relative")
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("{field} contains path traversal")
            }
        }
    }
    if path.as_os_str().is_empty() {
        bail!("{field} must not be empty")
    }
    Ok(())
}

fn cas_path(root: &Path, hex: &str) -> PathBuf {
    root.join("sha256").join(&hex[..2]).join(&hex[2..])
}

fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file =
        File::open(path).with_context(|| format!("opening artifact {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
            .context("artifact size overflows u64")?;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

fn verify_object(path: &Path, expected: &str, expected_size: u64) -> Result<()> {
    let (actual, size) = hash_file(path)?;
    if actual != expected || size != expected_size {
        bail!(
            "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
            path.display()
        )
    }
    Ok(())
}

fn copy_cas_object(
    source: &Path,
    root: &Path,
    expected: Option<&str>,
) -> Result<ArtifactReference> {
    let (actual, size) = hash_file(source)?;
    let expected = expected
        .map(|value| normalize_digest(value, "artifact sha256"))
        .transpose()?;
    if let Some(expected) = expected.as_deref() {
        if actual != expected {
            bail!(
                "artifact {} digest mismatch: expected {expected}, got {actual}",
                source.display()
            )
        }
    }
    let object = cas_path(root, &actual);
    if let Some(parent) = object.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating CAS directory {}", parent.display()))?;
    }
    if object.exists() {
        verify_object(&object, &actual, size)?;
    } else {
        let (tmp, mut output) = loop {
            let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp = object.with_file_name(format!(
                ".{}-{}-{nonce}.tmp",
                &actual[2..],
                std::process::id()
            ));
            match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(output) => break (tmp, output),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("creating CAS temporary object {}", tmp.display())
                    })
                }
            }
        };
        let result = (|| -> Result<()> {
            let mut input = File::open(source)?;
            std::io::copy(&mut input, &mut output)?;
            output.flush()?;
            output.sync_all()?;
            drop(output);
            verify_object(&tmp, &actual, size)?;
            match fs::rename(&tmp, &object) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    verify_object(&object, &actual, size)
                }
                Err(error) => Err(error)
                    .with_context(|| format!("installing CAS object {}", object.display())),
            }
        })();
        let _ = fs::remove_file(&tmp);
        result?;
    }
    Ok(ArtifactReference {
        kind: String::new(),
        sha256: actual.clone(),
        size_bytes: size,
        media_type: String::new(),
        cas_uri: digest_uri(&actual),
        source_name: None,
        required: true,
    })
}

fn ingest_artifacts(
    source_root: &Path,
    cas_root: &Path,
    paths: &[ArtifactPath],
) -> Result<(Vec<ArtifactReference>, Vec<MissingArtifact>)> {
    let source_root = fs::canonicalize(source_root).with_context(|| {
        format!(
            "canonicalizing artifact source root {}",
            source_root.display()
        )
    })?;
    fs::create_dir_all(cas_root)
        .with_context(|| format!("creating CAS root {}", cas_root.display()))?;
    let mut references = Vec::new();
    let mut missing = Vec::new();
    for artifact in paths {
        validate_relative_path(&artifact.path, "artifact path")?;
        let source = source_root.join(&artifact.path);
        let resolved = match fs::canonicalize(&source) {
            Ok(path) => path,
            Err(error) if !artifact.required && error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(MissingArtifact {
                    kind: artifact.kind.clone(),
                    path: artifact.path.to_string_lossy().into_owned(),
                    reason: "optional artifact is missing".to_string(),
                });
                continue;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("resolving artifact {}", source.display()))
            }
        };
        if !resolved.starts_with(&source_root) {
            bail!("artifact {} escapes source root", artifact.path.display())
        }
        let mut reference =
            copy_cas_object(&resolved, cas_root, artifact.expected_sha256.as_deref())?;
        reference.kind = artifact.kind.clone();
        reference.media_type = artifact
            .media_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        reference.source_name = Some(artifact.path.to_string_lossy().into_owned());
        reference.required = artifact.required;
        references.push(reference);
    }
    Ok((references, missing))
}

/// Return the default CAS directory paired with a ledger database.
pub(crate) fn artifacts_root(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("crucible-artifacts")
}

/// Stage ordinary report artifacts in the database's CAS before a caller opens
/// its compatibility transaction. The returned references are safe to attach
/// only after `copy_cas_object` has verified every byte and size.
pub(crate) fn stage_artifacts(
    db_path: &Path,
    paths: &[ArtifactPath],
) -> Result<Vec<ArtifactReference>> {
    let cas_root = artifacts_root(db_path);
    fs::create_dir_all(&cas_root)
        .with_context(|| format!("creating CAS root {}", cas_root.display()))?;
    paths
        .iter()
        .map(|artifact| {
            let source = fs::canonicalize(&artifact.path)
                .with_context(|| format!("resolving artifact {}", artifact.path.display()))?;
            let mut reference =
                copy_cas_object(&source, &cas_root, artifact.expected_sha256.as_deref())?;
            reference.kind = artifact.kind.clone();
            reference.media_type = artifact
                .media_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".to_string());
            reference.source_name = Some(artifact.path.display().to_string());
            reference.required = artifact.required;
            Ok(reference)
        })
        .collect()
}

/// Finalize one registered attempt after all artifact bytes are in the CAS.
pub(crate) fn finalize_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
    cas_root: &Path,
) -> Result<FinalizedAttempt> {
    validate_terminal(outcome)?;
    let (references, mut missing) = ingest_artifacts(source_root, cas_root, &outcome.artifacts)?;
    let mut outcome = outcome.clone();
    outcome.missing_artifacts.append(&mut missing);
    let mut conn = super::open_initialized(db_path)?;
    let tx = conn
        .transaction()
        .context("begin terminal attempt transaction")?;
    let result = terminal_update_tx(&tx, registration, &outcome, &references, now_ms()?)?;
    tx.commit().context("commit terminal attempt")?;
    Ok(result)
}

/// Same-transaction terminal import helper for adapters that already own a transaction.
pub(crate) fn import_terminal_attempt(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    references: &[ArtifactReference],
    now: i64,
) -> Result<ImportDisposition> {
    let references = references
        .iter()
        .map(|reference| {
            Ok(ArtifactReference {
                kind: reference.kind.clone(),
                sha256: normalize_digest(&reference.sha256, "artifact sha256")?,
                size_bytes: reference.size_bytes,
                media_type: reference.media_type.clone(),
                cas_uri: reference.cas_uri.clone(),
                source_name: reference.source_name.clone(),
                required: reference.required,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let before = existing_attempt(tx, &registration.identity.attempt_id)?;
    let _ = insert_registration_tx(tx, registration, now)?;
    let result = terminal_update_tx(tx, registration, outcome, &references, now)?;
    Ok(if before.is_some() && result.reused {
        ImportDisposition::Reused
    } else {
        ImportDisposition::Imported
    })
}

/// Mark stale registered attempts as lost without deleting evidence.
pub(crate) fn reconcile_stale_attempts(db_path: &Path, cutoff_unix_ms: i64) -> Result<usize> {
    let mut conn = super::open_initialized(db_path)?;
    let tx = conn
        .transaction()
        .context("begin stale-attempt reconciliation")?;
    let mut statement = tx.prepare(
        "SELECT attempt_id, record_json FROM eval_attempts
         WHERE status = 'registered' AND updated_at_unix_ms <= ?1
         ORDER BY attempt_id",
    )?;
    let rows = statement
        .query_map(params![cutoff_unix_ms], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let now = now_ms()?;
    for (attempt_id, raw) in &rows {
        let mut value = parse_json(raw, "registered attempt record")?;
        if let Some(object) = value.as_object_mut() {
            object.insert("status".to_string(), Value::String("lost".to_string()));
            object.insert(
                "failure_code".to_string(),
                Value::String("stale_attempt".to_string()),
            );
        }
        let (value, digest) = canonical_json(&value, "lost attempt record")?;
        tx.execute(
            "UPDATE eval_attempts SET record_digest=?1, status='lost', outcome='unknown',
                 quality_eligible=0, failure_class='infrastructure',
                 failure_code='stale_attempt', retryable=1, record_json=?2,
                 updated_at_unix_ms=?3 WHERE attempt_id=?4
                 AND status = 'registered'",
            params![digest, serde_json::to_string(&value)?, now, attempt_id],
        )?;
        let sequence = next_event_sequence(&tx, attempt_id)?;
        tx.execute(
            "INSERT INTO eval_attempt_events(
                 attempt_id, sequence, status, detail_json, created_at_unix_ms
             ) VALUES (?1,?2,'lost',?3,?4)",
            params![
                attempt_id,
                sequence,
                serde_json::to_string(&serde_json::json!({
                    "reason": "stale_attempt",
                    "record_digest": digest,
                }))?,
                now
            ],
        )?;
    }
    tx.commit().context("commit stale-attempt reconciliation")?;
    Ok(rows.len())
}

fn manifest_requested_treatment(requested: &Value) -> RequestedTreatment {
    let string = |name: &str| {
        requested
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    RequestedTreatment {
        model_provider: string("model_provider"),
        model_name: string("model_name"),
        reasoning_effort: string("reasoning_effort"),
        harness_name: string("harness_name"),
        harness_version: string("harness_version"),
        composition: string("composition"),
        requested: requested.clone(),
    }
}

fn manifest_outcome(attempt: &ManifestAttempt, artifacts: Vec<ArtifactPath>) -> TerminalOutcome {
    TerminalOutcome {
        status: attempt.status.clone(),
        outcome: attempt.outcome.clone(),
        quality_eligible: attempt.quality_eligible,
        failure_class: attempt.failure_class.clone(),
        failure_code: attempt.failure_code.clone(),
        retryable: attempt.retryable,
        observed_model_provider: attempt.observed_model_provider.clone(),
        observed_model_name: attempt.observed_model_name.clone(),
        observed_reasoning_effort: attempt.observed_reasoning_effort.clone(),
        observed_harness_name: attempt.observed_harness_name.clone(),
        observed_harness_version: attempt.observed_harness_version.clone(),
        observed_composition: attempt.observed_composition.clone(),
        judge_calibration_status: attempt.judge_calibration_status.clone(),
        score: attempt.score.clone(),
        usage: attempt.usage.clone(),
        decision: attempt.decision.clone(),
        started_at: attempt.started_at.clone(),
        finished_at: attempt.finished_at.clone(),
        artifacts,
        missing_artifacts: attempt.missing_artifacts.clone(),
    }
}

fn resolve_definition(
    reference: &str,
    by_eval: &HashMap<String, NormalizedDefinition>,
    by_digest: &HashMap<String, NormalizedDefinition>,
) -> Result<NormalizedDefinition> {
    if let Some(value) = by_eval.get(reference) {
        return Ok(value.clone());
    }
    let digest = normalize_digest(reference, "definition reference")?;
    by_digest
        .get(&format!("sha256:{digest}"))
        .cloned()
        .with_context(|| format!("unknown definition reference {reference:?}"))
}

fn resolve_treatment(
    reference: &str,
    by_name: &HashMap<String, RequestedTreatment>,
    by_digest: &HashMap<String, RequestedTreatment>,
) -> Result<RequestedTreatment> {
    if let Some(value) = by_name.get(reference) {
        return Ok(value.clone());
    }
    let digest = normalize_digest(reference, "treatment reference")?;
    by_digest
        .get(&format!("sha256:{digest}"))
        .cloned()
        .with_context(|| format!("unknown treatment reference {reference:?}"))
}

fn prepared_registration(
    attempt: &ManifestAttempt,
    definition: NormalizedDefinition,
    treatment: RequestedTreatment,
) -> AttemptRegistration {
    AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: attempt.attempt_id.clone(),
            idempotency_key: attempt.idempotency_key.clone(),
            source: attempt.source.clone(),
            benchmark_id: attempt.benchmark_id.clone(),
            task_id: attempt.task_id.clone(),
        },
        definition,
        treatment,
    }
}

/// Import a complete manifest with one database transaction after all files pass validation.
pub(crate) fn import_manifest(
    db_path: &Path,
    manifest_path: &Path,
    source_root: &Path,
    cas_root: Option<&Path>,
) -> Result<ImportReport> {
    let manifest_bytes = fs::read(manifest_path)
        .with_context(|| format!("reading manifest {}", manifest_path.display()))?;
    let manifest: AttemptImportManifest = serde_json::from_slice(&manifest_bytes)
        .with_context(|| format!("parsing manifest {}", manifest_path.display()))?;
    if manifest.schema_version != IMPORT_SCHEMA {
        bail!("unsupported manifest schema {:?}", manifest.schema_version)
    }
    let cas_root = cas_root
        .map(PathBuf::from)
        .unwrap_or_else(|| artifacts_root(db_path));
    let mut definitions_by_eval = HashMap::new();
    let mut definitions_by_digest = HashMap::new();
    for item in &manifest.definitions {
        let definition = item.clone();
        let (digest, _) = definition_material(&definition)?;
        if let Some(previous) =
            definitions_by_eval.insert(definition.eval_id.clone(), definition.clone())
        {
            if previous != definition {
                bail!(
                    "definition eval_id {} has conflicting content",
                    definition.eval_id
                )
            }
        }
        if let Some(previous) = definitions_by_digest.insert(digest.clone(), definition.clone()) {
            if previous != definition {
                bail!("definition digest {digest} has ambiguous content")
            }
        }
    }
    let mut treatments_by_name = HashMap::new();
    let mut treatments_by_digest: HashMap<String, RequestedTreatment> = HashMap::new();
    for item in &manifest.treatments {
        if item.name.trim().is_empty() {
            bail!("treatment name must not be empty")
        }
        let treatment = manifest_requested_treatment(&item.requested);
        let (digest, _) = treatment_material(&treatment)?;
        if let Some(previous) = treatments_by_name.insert(item.name.clone(), treatment.clone()) {
            if treatment_material(&previous)?.0 != digest {
                bail!("treatment name {} has conflicting content", item.name)
            }
        }
        if let Some(previous) = treatments_by_digest.get(&digest) {
            if previous.requested != treatment.requested {
                bail!("treatment digest {digest} has conflicting requested content")
            }
        } else {
            treatments_by_digest.insert(digest, treatment);
        }
    }
    let mut prepared = Vec::new();
    let mut all_missing = Vec::new();
    let mut artifact_count = 0_usize;
    for attempt in &manifest.attempts {
        all_missing.extend(attempt.missing_artifacts.iter().cloned());
        let definition = resolve_definition(
            &attempt.definition,
            &definitions_by_eval,
            &definitions_by_digest,
        )?;
        let treatment = resolve_treatment(
            &attempt.treatment,
            &treatments_by_name,
            &treatments_by_digest,
        )?;
        let artifact_paths = attempt
            .artifacts
            .iter()
            .map(|artifact| ArtifactPath {
                kind: artifact.kind.clone(),
                path: artifact.path.clone(),
                expected_sha256: artifact.sha256.clone(),
                media_type: artifact.media_type.clone(),
                required: artifact.required,
            })
            .collect::<Vec<_>>();
        validate_terminal(&manifest_outcome(attempt, Vec::new()))?;
        let (references, missing) = ingest_artifacts(source_root, &cas_root, &artifact_paths)?;
        artifact_count += references.len();
        all_missing.extend(missing.iter().cloned());
        let mut outcome = manifest_outcome(attempt, artifact_paths);
        outcome.missing_artifacts.extend(missing);
        prepared.push((
            prepared_registration(attempt, definition, treatment),
            outcome,
            references,
        ));
    }
    let mut conn = super::open_initialized(db_path)?;
    let tx = conn.transaction().context("begin manifest import")?;
    let mut imported = 0;
    let mut reused = 0;
    for (registration, outcome, references) in prepared {
        let disposition =
            import_terminal_attempt(&tx, &registration, &outcome, &references, now_ms()?)?;
        match disposition {
            ImportDisposition::Imported => imported += 1,
            ImportDisposition::Reused => reused += 1,
        }
    }
    tx.commit().context("commit manifest import")?;
    Ok(ImportReport {
        schema_version: IMPORT_SCHEMA,
        db: db_path.display().to_string(),
        manifest: manifest_path.display().to_string(),
        definitions: manifest.definitions.len(),
        treatments: manifest.treatments.len(),
        attempts: manifest.attempts.len(),
        imported,
        reused,
        artifacts: artifact_count,
        missing_artifacts: all_missing,
    })
}

fn row_to_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<AttemptSummary> {
    let quality: i64 = row.get(11)?;
    Ok(AttemptSummary {
        attempt_id: row.get(0)?,
        idempotency_key: row.get(1)?,
        record_digest: row.get(2)?,
        definition_digest: row.get(3)?,
        eval_id: row.get(4)?,
        treatment_digest: row.get(5)?,
        model: row.get(6)?,
        harness: row.get(7)?,
        composition: row.get(21)?,
        source: row.get(8)?,
        benchmark_id: row.get(9)?,
        task_id: row.get(10)?,
        quality_eligible: quality != 0,
        status: row.get(12)?,
        outcome: row.get(13)?,
        failure_class: row.get(14)?,
        failure_code: row.get(15)?,
        retryable: row.get::<_, Option<i64>>(16)?.map(|value| value != 0),
        judge_calibration_status: row.get(27)?,
        started_at: row.get(17)?,
        finished_at: row.get(18)?,
        created_at_unix_ms: row.get(19)?,
        updated_at_unix_ms: row.get(20)?,
        score: row.get(22)?,
        cost_usd: row.get(23)?,
        decision: row.get(24)?,
        source_repo: row.get(25)?,
        source_revision: row.get(26)?,
    })
}

const SUMMARY_SELECT: &str = "SELECT a.attempt_id, a.idempotency_key, a.record_digest,
    a.definition_digest, d.eval_id, a.treatment_digest,
    COALESCE(a.observed_model_name, t.model_name),
    COALESCE(a.observed_harness_name, t.harness_name), a.source,
    a.benchmark_id, a.task_id, a.quality_eligible, a.status, a.outcome,
    a.failure_class, a.failure_code, a.retryable, a.started_at, a.finished_at,
    a.created_at_unix_ms, a.updated_at_unix_ms,
    COALESCE(a.observed_composition, t.composition), a.point, a.cost_usd,
    a.decision, d.source_repo, d.source_revision,
    json_extract(a.record_json, '$.terminal.judge_calibration_status')
    FROM eval_attempts a
    JOIN eval_definitions d ON d.definition_digest = a.definition_digest
    JOIN eval_treatments t ON t.treatment_digest = a.treatment_digest";
const ATTEMPT_TIME_MS_SQL: &str = "COALESCE(CAST(strftime('%s', a.started_at) AS INTEGER) * 1000 + CAST(substr(strftime('%f', a.started_at), 4, 3) AS INTEGER), a.created_at_unix_ms)";

/// Query normalized attempts using every public list filter.
pub(crate) fn list_attempts(db_path: &Path, filter: &AttemptListFilter) -> Result<AttemptList> {
    use rusqlite::types::Value as SqlValue;

    let conn = super::open_initialized(db_path)?;
    let mut sql = format!("{SUMMARY_SELECT} WHERE 1=1");
    let mut values: Vec<SqlValue> = Vec::new();
    if let Some(value) = &filter.eval_id {
        sql.push_str(" AND d.eval_id = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.benchmark_id {
        sql.push_str(" AND a.benchmark_id = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.task_id {
        sql.push_str(" AND a.task_id = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.model {
        sql.push_str(" AND (t.model_name = ? OR a.observed_model_name = ?)");
        values.push(SqlValue::Text(value.clone()));
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.harness {
        sql.push_str(" AND (t.harness_name = ? OR a.observed_harness_name = ?)");
        values.push(SqlValue::Text(value.clone()));
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.composition {
        sql.push_str(" AND (t.composition = ? OR a.observed_composition = ?)");
        values.push(SqlValue::Text(value.clone()));
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.source {
        sql.push_str(" AND a.source = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.status {
        sql.push_str(" AND a.status = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.outcome {
        sql.push_str(" AND a.outcome = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.failure_class {
        sql.push_str(" AND a.failure_class = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.judge_calibration_status {
        sql.push_str(" AND json_extract(a.record_json, '$.terminal.judge_calibration_status') = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = filter.min_score {
        sql.push_str(" AND a.point >= ?");
        values.push(SqlValue::Real(value));
    }
    if let Some(value) = filter.max_score {
        sql.push_str(" AND a.point <= ?");
        values.push(SqlValue::Real(value));
    }
    if let Some(value) = &filter.decision {
        sql.push_str(" AND a.decision LIKE '%' || ? || '%'");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = filter.min_cost_usd {
        sql.push_str(" AND a.cost_usd >= ?");
        values.push(SqlValue::Real(value));
    }
    if let Some(value) = filter.max_cost_usd {
        sql.push_str(" AND a.cost_usd <= ?");
        values.push(SqlValue::Real(value));
    }
    if let Some(value) = &filter.source_repo {
        sql.push_str(" AND d.source_repo = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.source_revision {
        sql.push_str(" AND d.source_revision = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = filter.quality_eligible {
        sql.push_str(" AND a.quality_eligible = ?");
        values.push(SqlValue::Integer(bool_i64(value)));
    }
    if let Some(value) = filter.from_unix_ms {
        sql.push_str(&format!(" AND {ATTEMPT_TIME_MS_SQL} >= ?"));
        values.push(SqlValue::Integer(value));
    }
    if let Some(value) = filter.until_unix_ms {
        sql.push_str(&format!(" AND {ATTEMPT_TIME_MS_SQL} <= ?"));
        values.push(SqlValue::Integer(value));
    }
    sql.push_str(&format!(
        " ORDER BY {ATTEMPT_TIME_MS_SQL} DESC, a.attempt_id DESC"
    ));
    if let Some(limit) = filter.limit {
        if limit < 0 {
            bail!("limit must not be negative")
        }
        sql.push_str(" LIMIT ?");
        values.push(SqlValue::Integer(limit));
    }
    let mut statement = conn.prepare(&sql)?;
    let attempts = statement
        .query_map(rusqlite::params_from_iter(values.iter()), row_to_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(AttemptList {
        schema_version: SCHEMA_VERSION,
        db: db_path.display().to_string(),
        filter: filter.clone(),
        attempts,
    })
}

fn query_artifact_references(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Vec<ArtifactReference>> {
    let mut statement = conn.prepare(
        "SELECT aa.kind, a.sha256, a.size_bytes, a.media_type, a.cas_uri,
                aa.source_name, aa.required
         FROM eval_attempt_artifacts aa
         JOIN eval_artifacts a ON a.sha256 = aa.sha256
         WHERE aa.attempt_id = ?1
         ORDER BY aa.kind, a.sha256",
    )?;
    let rows = statement.query_map(params![attempt_id], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get::<_, i64>(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get::<_, i64>(6)? != 0,
        ))
    })?;
    let mut references = Vec::new();
    for row in rows {
        let (kind, sha256, size_bytes, media_type, cas_uri, source_name, required) = row?;
        references.push(ArtifactReference {
            kind,
            sha256,
            size_bytes: u64::try_from(size_bytes).context("artifact size is negative")?,
            media_type,
            cas_uri,
            source_name,
            required,
        });
    }
    Ok(references)
}

/// Show one attempt, including immutable definition/treatment and event history.
pub(crate) fn show_attempt(db_path: &Path, attempt_id: &str) -> Result<AttemptDetail> {
    let conn = super::open_initialized(db_path)?;
    let summary = conn
        .query_row(
            &format!("{SUMMARY_SELECT} WHERE a.attempt_id = ?1"),
            params![attempt_id],
            row_to_summary,
        )
        .with_context(|| format!("attempt {attempt_id} not found"))?;
    let definition_json: String = conn.query_row(
        "SELECT definition_json FROM eval_definitions WHERE definition_digest = ?1",
        params![summary.definition_digest],
        |row| row.get(0),
    )?;
    let requested_json: String = conn.query_row(
        "SELECT requested_json FROM eval_treatments WHERE treatment_digest = ?1",
        params![summary.treatment_digest],
        |row| row.get(0),
    )?;
    let record_json: String = conn.query_row(
        "SELECT record_json FROM eval_attempts WHERE attempt_id = ?1",
        params![attempt_id],
        |row| row.get(0),
    )?;
    let observed = parse_json(&record_json, "attempt record")?
        .get("terminal")
        .cloned()
        .unwrap_or(Value::Null);
    let mut events = conn.prepare(
        "SELECT event_id, sequence, status, detail_json, created_at_unix_ms
         FROM eval_attempt_events WHERE attempt_id = ?1 ORDER BY sequence",
    )?;
    let events = events
        .query_map(params![attempt_id], |row| {
            let detail: String = row.get(3)?;
            Ok(AttemptEvent {
                event_id: row.get(0)?,
                sequence: row.get(1)?,
                status: row.get(2)?,
                detail: parse_json(&detail, "event detail").unwrap_or(Value::Null),
                created_at_unix_ms: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let artifacts = query_artifact_references(&conn, attempt_id)?;
    Ok(AttemptDetail {
        schema_version: SCHEMA_VERSION,
        db: db_path.display().to_string(),
        attempt: summary,
        definition: parse_json(&definition_json, "definition")?,
        requested_treatment: parse_json(&requested_json, "requested treatment")?,
        observed_treatment: observed,
        record: parse_json(&record_json, "attempt record")?,
        events,
        artifacts,
    })
}

/// Resolve one durable `cas://sha256/<digest>` URI through the ledger index.
pub(crate) fn resolve_artifact_uri(
    db_path: &Path,
    artifacts_root: &Path,
    uri: &str,
) -> Result<PathBuf> {
    let digest = uri
        .strip_prefix(CAS_SCHEME)
        .with_context(|| format!("unsupported artifact URI {uri:?}"))?;
    let digest = normalize_digest(digest, "artifact URI digest")?;
    let conn = super::open_initialized(db_path)?;
    let (size, stored_uri): (i64, String) = conn
        .query_row(
            "SELECT size_bytes, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![digest],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .with_context(|| format!("artifact URI {uri:?} is not indexed"))?;
    if stored_uri != uri {
        bail!("artifact URI {uri:?} does not match its indexed digest")
    }
    let path = cas_path(artifacts_root, &digest);
    verify_object(
        &path,
        &digest,
        u64::try_from(size).context("artifact size is negative")?,
    )?;
    Ok(path)
}
fn database_integrity(conn: &Connection) -> Result<String> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .context("checking SQLite integrity")
}

fn referenced_hashes(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare("SELECT sha256 FROM eval_artifacts ORDER BY sha256")?;
    let hashes = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok(hashes)
}

fn scan_cas_objects(root: &Path) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let sha_root = root.join("sha256");
    if !sha_root.exists() {
        return Ok(found);
    }
    for prefix in fs::read_dir(&sha_root)? {
        let prefix = prefix?;
        if !prefix.file_type()?.is_dir() {
            continue;
        }
        let prefix_name = prefix.file_name().to_string_lossy().into_owned();
        if prefix_name.len() != 2 || !prefix_name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        for object in fs::read_dir(prefix.path())? {
            let object = object?;
            if !object.file_type()?.is_file() {
                continue;
            }
            let suffix = object.file_name().to_string_lossy().into_owned();
            let hex = format!("{prefix_name}{suffix}").to_ascii_lowercase();
            if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                found.insert(hex);
            }
        }
    }
    Ok(found)
}

/// Verify SQLite integrity and every referenced CAS object.
pub(crate) fn verify(db_path: &Path, artifact_root: Option<&Path>) -> Result<VerifyReport> {
    let root = artifact_root
        .map(PathBuf::from)
        .unwrap_or_else(|| artifacts_root(db_path));
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening ledger {}", db_path.display()))?;
    let integrity = database_integrity(&conn)?;
    let hashes = referenced_hashes(&conn)?;
    let mut missing = Vec::new();
    let mut corrupt = Vec::new();
    for hash in &hashes {
        let object = cas_path(&root, hash);
        if !object.exists() {
            missing.push(hash.clone());
            continue;
        }
        let (expected_size, expected_uri): (i64, String) = conn.query_row(
            "SELECT size_bytes, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if expected_uri != digest_uri(hash) {
            corrupt.push(format!("{hash}: CAS URI does not match digest"));
            continue;
        }
        if let Err(error) = verify_object(&object, hash, u64::try_from(expected_size).unwrap_or(0))
        {
            corrupt.push(format!("{hash}: {error}"));
        }
    }
    let found = scan_cas_objects(&root)?;
    let orphan_objects = found.difference(&hashes).cloned().collect::<Vec<_>>();
    let ok = integrity == "ok" && missing.is_empty() && corrupt.is_empty();
    Ok(VerifyReport {
        schema_version: SCHEMA_VERSION,
        db: db_path.display().to_string(),
        artifacts_root: root.display().to_string(),
        database_integrity: integrity,
        checked_artifacts: hashes.len(),
        missing_objects: missing,
        corrupt_objects: corrupt,
        orphan_objects,
        ok,
    })
}
fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|v| v.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)?;
    Ok(())
}

fn backup_manifest_value(manifest: &BackupManifest) -> Result<Value> {
    let mut value = serde_json::to_value(manifest)?;
    value
        .as_object_mut()
        .expect("backup manifest serializes as object")
        .remove("manifest_digest");
    Ok(canonical_value(value))
}

fn backup_manifest_digest(manifest: &BackupManifest) -> Result<String> {
    canonical_digest(&backup_manifest_value(manifest)?, "backup manifest")
}

fn copy_backup_artifact(source_root: &Path, dest_root: &Path, hash: &str, size: u64) -> Result<()> {
    let source = cas_path(source_root, hash);
    verify_object(&source, hash, size)?;
    let destination = cas_path(dest_root, hash);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    if destination.exists() {
        verify_object(&destination, hash, size)?;
    } else {
        fs::copy(&source, &destination)?;
        verify_object(&destination, hash, size)?;
    }
    Ok(())
}

/// Create an immutable backup directory using SQLite's online backup API.
pub(crate) fn backup(db_path: &Path, artifacts_root: &Path, out: &Path) -> Result<BackupReport> {
    if out.exists() {
        bail!("backup target {} already exists", out.display())
    }
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = parent.join(format!(
        ".{}.staging-{}",
        out.file_name().and_then(|v| v.to_str()).unwrap_or("backup"),
        std::process::id()
    ));
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    fs::create_dir_all(stage.join("artifacts"))?;
    let staged_db = stage.join("ledger.sqlite");
    let source = Connection::open(db_path)
        .with_context(|| format!("opening source ledger {}", db_path.display()))?;
    let mut destination =
        Connection::open(&staged_db).context("opening SQLite backup destination")?;
    let backup = rusqlite::backup::Backup::new(&source, &mut destination)
        .context("initializing SQLite online backup")?;
    backup
        .run_to_completion(100, Duration::from_millis(50), None)
        .context("running SQLite online backup")?;
    drop(backup);
    drop(destination);
    let staged_conn = Connection::open(&staged_db)?;
    if database_integrity(&staged_conn)? != "ok" {
        bail!("SQLite backup failed integrity check")
    }
    let hashes = referenced_hashes(&staged_conn)?;
    let mut artifacts = Vec::new();
    for hash in hashes {
        let (size, media_type, cas_uri): (i64, String, String) = staged_conn.query_row(
            "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let size = u64::try_from(size).context("backup artifact size is negative")?;
        copy_backup_artifact(artifacts_root, &stage.join("artifacts"), &hash, size)?;
        artifacts.push(BackupArtifact {
            sha256: hash,
            size_bytes: size,
            media_type,
            cas_uri,
        });
    }
    artifacts.sort_by(|left, right| left.sha256.cmp(&right.sha256));
    let (db_sha256, db_size) = hash_file(&staged_db)?;
    let mut manifest = BackupManifest {
        schema_version: BACKUP_SCHEMA.to_string(),
        database: BackupDatabase {
            sha256: format!("sha256:{db_sha256}"),
            size_bytes: db_size,
        },
        artifacts,
        manifest_digest: String::new(),
    };
    manifest.manifest_digest = backup_manifest_digest(&manifest)?;
    let manifest_json = serde_json::to_vec_pretty(&manifest)?;
    write_file_atomic(&stage.join("manifest.json"), &manifest_json)?;
    let manifest_sha256 = format!("sha256:{:x}", Sha256::digest(&manifest_json));
    drop(staged_conn);
    drop(source);
    fs::rename(&stage, out).context("installing immutable backup directory")?;
    Ok(BackupReport {
        schema_version: BACKUP_SCHEMA,
        backup: out.display().to_string(),
        database_sha256: manifest.database.sha256,
        artifacts: manifest.artifacts.len(),
        manifest_sha256,
    })
}

fn load_backup(backup: &Path) -> Result<(BackupManifest, PathBuf)> {
    let manifest_path = backup.join("manifest.json");
    let bytes =
        fs::read(&manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: BackupManifest =
        serde_json::from_slice(&bytes).context("parsing backup manifest")?;
    if manifest.schema_version != BACKUP_SCHEMA {
        bail!("unsupported backup schema {:?}", manifest.schema_version)
    }
    if backup_manifest_digest(&manifest)? != manifest.manifest_digest {
        bail!("backup manifest digest mismatch")
    }
    Ok((manifest, backup.join("ledger.sqlite")))
}

/// Restore a verified backup into absent target paths.
fn normalized_target_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut probe = absolute.clone();
    let mut missing = Vec::new();
    while !probe.exists() {
        let name = probe.file_name().with_context(|| {
            format!("restore target {} has no existing ancestor", path.display())
        })?;
        missing.push(name.to_os_string());
        if !probe.pop() {
            bail!("restore target {} has no existing ancestor", path.display())
        }
    }
    let mut normalized = fs::canonicalize(&probe)?;
    for name in missing.iter().rev() {
        normalized.push(name);
    }
    Ok(normalized)
}

fn install_restore_targets(
    stage: &Path,
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
) -> Result<()> {
    let mut installed_artifacts = false;
    let mut installed_db = false;
    let result = (|| -> Result<()> {
        fs::rename(staged_artifacts, artifacts_root)
            .context("installing restored artifact root")?;
        installed_artifacts = true;
        fs::rename(staged_db, db_path).context("installing restored database")?;
        installed_db = true;
        fs::remove_dir_all(stage).context("removing restore staging")?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            if installed_db {
                let _ = fs::remove_file(db_path);
            }
            if installed_artifacts {
                let _ = fs::remove_dir_all(artifacts_root);
            }
            let _ = fs::remove_dir_all(stage);
            Err(error)
        }
    }
}

pub(crate) fn restore(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
) -> Result<RestoreReport> {
    let db_target = normalized_target_path(db_path)?;
    let artifacts_target = normalized_target_path(artifacts_root)?;
    if db_target == artifacts_target
        || db_target.starts_with(&artifacts_target)
        || artifacts_target.starts_with(&db_target)
    {
        bail!(
            "restore database and artifact targets overlap: {} and {}",
            db_path.display(),
            artifacts_root.display()
        )
    }
    if fs::symlink_metadata(db_path).is_ok() {
        bail!(
            "restore target database {} already exists",
            db_path.display()
        )
    }
    if fs::symlink_metadata(artifacts_root).is_ok() {
        bail!(
            "restore target artifacts {} already exists",
            artifacts_root.display()
        )
    }
    let (manifest, backup_db) = load_backup(backup)?;
    let (actual_db_hash, actual_db_size) = hash_file(&backup_db)?;
    let expected_db_hash = normalize_digest(&manifest.database.sha256, "backup database sha256")?;
    if actual_db_hash != expected_db_hash || actual_db_size != manifest.database.size_bytes {
        bail!("backup database bytes do not match manifest")
    }
    let backup_conn = Connection::open(&backup_db)?;
    if database_integrity(&backup_conn)? != "ok" {
        bail!("backup database failed integrity check")
    }
    let database_hashes = referenced_hashes(&backup_conn)?;
    let manifest_hashes = manifest
        .artifacts
        .iter()
        .map(|artifact| normalize_digest(&artifact.sha256, "backup artifact sha256"))
        .collect::<Result<BTreeSet<_>>>()?;
    if database_hashes != manifest_hashes {
        bail!("backup artifact manifest does not match database references")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        let (size, media_type, cas_uri): (i64, String, String) = backup_conn.query_row(
            "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if u64::try_from(size).unwrap_or(0) != artifact.size_bytes
            || media_type != artifact.media_type
            || cas_uri != artifact.cas_uri
        {
            bail!("backup artifact metadata does not match database")
        }
    }
    drop(backup_conn);
    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let artifact_parent = artifacts_root.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(artifact_parent)?;
    let stage = parent.join(format!(
        ".restore-staging-{}-{}",
        std::process::id(),
        CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut installed = false;
    let result = (|| -> Result<RestoreReport> {
        let staged_artifacts = stage.join("artifacts");
        fs::create_dir_all(&staged_artifacts)?;
        let staged_db = stage.join("ledger.sqlite");
        fs::copy(&backup_db, &staged_db)?;
        for artifact in &manifest.artifacts {
            let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
            copy_backup_artifact(
                &backup.join("artifacts"),
                &staged_artifacts,
                &hash,
                artifact.size_bytes,
            )?;
        }
        let staged_report = verify(&staged_db, Some(&staged_artifacts))?;
        if !staged_report.ok
            || !staged_report.missing_objects.is_empty()
            || !staged_report.corrupt_objects.is_empty()
        {
            bail!("staged restore failed integrity verification")
        }
        install_restore_targets(
            &stage,
            &staged_db,
            &staged_artifacts,
            db_path,
            artifacts_root,
        )?;
        installed = true;
        let final_report = verify(db_path, Some(artifacts_root))?;
        if !final_report.ok {
            bail!("restored ledger failed final integrity verification")
        }
        let attempts = list_attempts(db_path, &AttemptListFilter::default())?
            .attempts
            .len();
        Ok(RestoreReport {
            schema_version: BACKUP_SCHEMA,
            backup: backup.display().to_string(),
            db: db_path.display().to_string(),
            artifacts_root: artifacts_root.display().to_string(),
            attempts,
            artifacts: manifest.artifacts.len(),
        })
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if installed {
                let _ = fs::remove_file(db_path);
                let _ = fs::remove_dir_all(artifacts_root);
            }
            let _ = fs::remove_dir_all(&stage);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("crucible-ledger-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn registration(_root: &Path) -> AttemptRegistration {
        AttemptRegistration {
            identity: AttemptIdentity {
                attempt_id: "attempt-1".to_string(),
                idempotency_key: "key-1".to_string(),
                source: "test".to_string(),
                benchmark_id: "bench".to_string(),
                task_id: Some("task".to_string()),
            },
            definition: NormalizedDefinition {
                eval_id: "eval".to_string(),
                schema_version: Some("v1".to_string()),
                definition: serde_json::json!({"b": 2, "a": 1}),
                source_repo: Some("misty-step/crucible".to_string()),
                source_revision: Some("0123456789abcdef".to_string()),
            },
            treatment: RequestedTreatment {
                model_provider: Some("provider".to_string()),
                model_name: Some("model".to_string()),
                reasoning_effort: None,
                harness_name: Some("harness".to_string()),
                harness_version: None,
                composition: Some("full".to_string()),
                requested: serde_json::json!({"model_name":"model"}),
            },
        }
    }

    fn completed(root: &Path) -> TerminalOutcome {
        let artifact = root.join("evidence.txt");
        fs::write(&artifact, b"durable evidence").unwrap();
        TerminalOutcome {
            status: "completed".to_string(),
            outcome: "pass".to_string(),
            quality_eligible: true,
            observed_composition: Some("full".to_string()),
            judge_calibration_status: Some("unlocked".to_string()),
            score: ScoreFields {
                metric: Some("pass_rate".to_string()),
                successes: Some(1),
                sample_size: Some(1),
                point: Some(1.0),
                lower: Some(0.2),
                upper: Some(1.0),
                confidence: Some(0.95),
                interval_method: Some("wilson".to_string()),
            },
            usage: UsageFields {
                input_tokens: Some(10),
                cache_tokens: Some(2),
                output_tokens: Some(3),
                cost_usd: Some(0.25),
                latency_ms: Some(100),
            },
            decision: Some("ship".to_string()),
            artifacts: vec![ArtifactPath {
                kind: "evidence".to_string(),
                path: PathBuf::from("evidence.txt"),
                expected_sha256: None,
                media_type: Some("text/plain".to_string()),
                required: true,
            }],
            ..TerminalOutcome::default()
        }
    }

    #[test]
    fn registration_commits_and_terminal_retry_is_idempotent() {
        let root = scratch("retry");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        let outcome = completed(&root);
        let first = finalize_attempt(&db, &registration, &outcome, &root, &cas).unwrap();
        let second = finalize_attempt(&db, &registration, &outcome, &root, &cas).unwrap();
        assert!(!first.reused);
        assert!(second.reused);
        assert_eq!(first.record_digest, second.record_digest);
    }

    #[test]
    fn invalid_attempts_cannot_enter_quality_denominators() {
        let root = scratch("invalid-quality");
        let db = root.join("ledger.sqlite");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        let invalid = TerminalOutcome {
            status: "invalid".to_string(),
            outcome: "unknown".to_string(),
            quality_eligible: true,
            failure_class: Some("infrastructure".to_string()),
            failure_code: Some("provider_timeout".to_string()),
            retryable: Some(true),
            score: ScoreFields {
                sample_size: Some(1),
                point: Some(1.0),
                ..ScoreFields::default()
            },
            ..TerminalOutcome::default()
        };
        let error =
            finalize_attempt(&db, &registration, &invalid, &root, &root.join("cas")).unwrap_err();
        assert!(error
            .to_string()
            .contains("failure metadata is incompatible with quality-eligible attempts"));
    }

    #[test]
    fn wrong_artifact_digest_rolls_back_import_without_rows() {
        let root = scratch("digest");
        let db = root.join("ledger.sqlite");
        fs::write(root.join("evidence.txt"), b"evidence").unwrap();
        let manifest = serde_json::json!({
            "schema_version": IMPORT_SCHEMA,
            "definitions": [{"eval_id":"eval","definition":{"x":1}}],
            "treatments": [{"name":"default","requested":{"model_name":"model"}}],
            "attempts": [{
                "attempt_id":"a","idempotency_key":"k","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,
                "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}]
            }]
        });
        let path = root.join("manifest.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(import_manifest(&db, &path, &root, Some(&root.join("cas"))).is_err());
        if db.exists() {
            let conn = Connection::open(db).unwrap();
            let count: i64 = conn
                .query_row("SELECT count(*) FROM eval_attempts", [], |row| row.get(0))
                .unwrap_or(0);
            assert_eq!(count, 0);
        }
    }

    #[test]
    fn list_filters_every_operational_attempt_dimension() {
        let root = scratch("filters");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        finalize_attempt(&db, &registration, &completed(&root), &root, &cas).unwrap();

        let mut failed_registration = registration.clone();
        failed_registration.identity.attempt_id = "attempt-2".to_string();
        failed_registration.identity.idempotency_key = "key-2".to_string();
        register_attempt(&db, &failed_registration).unwrap();
        let failed = TerminalOutcome {
            status: "invalid".to_string(),
            outcome: "unknown".to_string(),
            quality_eligible: false,
            failure_class: Some("infrastructure".to_string()),
            failure_code: Some("provider_timeout".to_string()),
            ..TerminalOutcome::default()
        };
        finalize_attempt(&db, &failed_registration, &failed, &root, &cas).unwrap();

        let list = list_attempts(
            &db,
            &AttemptListFilter {
                eval_id: Some("eval".to_string()),
                benchmark_id: Some("bench".to_string()),
                task_id: Some("task".to_string()),
                model: Some("model".to_string()),
                harness: Some("harness".to_string()),
                composition: Some("full".to_string()),
                source: Some("test".to_string()),
                status: Some("completed".to_string()),
                outcome: Some("pass".to_string()),
                judge_calibration_status: Some("unlocked".to_string()),
                min_score: Some(0.9),
                max_score: Some(1.0),
                decision: Some("shi".to_string()),
                min_cost_usd: Some(0.2),
                max_cost_usd: Some(0.3),
                source_repo: Some("misty-step/crucible".to_string()),
                source_revision: Some("0123456789abcdef".to_string()),
                quality_eligible: Some(true),
                ..AttemptListFilter::default()
            },
        )
        .unwrap();
        assert_eq!(list.attempts.len(), 1);
        let attempt = &list.attempts[0];
        assert_eq!(attempt.composition.as_deref(), Some("full"));
        assert_eq!(
            attempt.judge_calibration_status.as_deref(),
            Some("unlocked")
        );
        assert_eq!(attempt.score, Some(1.0));
        assert_eq!(attempt.cost_usd, Some(0.25));
        assert_eq!(attempt.decision.as_deref(), Some("ship"));
        assert_eq!(attempt.source_repo.as_deref(), Some("misty-step/crucible"));

        let failures = list_attempts(
            &db,
            &AttemptListFilter {
                failure_class: Some("infrastructure".to_string()),
                ..AttemptListFilter::default()
            },
        )
        .unwrap();
        assert_eq!(failures.attempts.len(), 1);
        assert_eq!(
            failures.attempts[0].failure_code.as_deref(),
            Some("provider_timeout")
        );
    }
    #[test]
    fn list_preserves_fractional_millisecond_bounds_and_order() {
        let root = scratch("fractional-time");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        for millis in ["900", "500", "100"] {
            let mut registration = registration(&root);
            registration.identity.attempt_id = format!("attempt-{millis}");
            registration.identity.idempotency_key = format!("key-{millis}");
            register_attempt(&db, &registration).unwrap();
            let mut outcome = completed(&root);
            outcome.started_at = Some(format!("1970-01-01T00:00:00.{millis}Z"));
            finalize_attempt(&db, &registration, &outcome, &root, &cas).unwrap();
        }
        let bounded = list_attempts(
            &db,
            &AttemptListFilter {
                from_unix_ms: Some(500),
                until_unix_ms: Some(900),
                ..AttemptListFilter::default()
            },
        )
        .unwrap();
        assert_eq!(
            bounded
                .attempts
                .iter()
                .map(|attempt| attempt.attempt_id.as_str())
                .collect::<Vec<_>>(),
            vec!["attempt-900", "attempt-500"]
        );
        let exact = list_attempts(
            &db,
            &AttemptListFilter {
                from_unix_ms: Some(900),
                until_unix_ms: Some(900),
                ..AttemptListFilter::default()
            },
        )
        .unwrap();
        assert_eq!(exact.attempts[0].attempt_id, "attempt-900");
        let lower = list_attempts(
            &db,
            &AttemptListFilter {
                until_unix_ms: Some(100),
                ..AttemptListFilter::default()
            },
        )
        .unwrap();
        assert_eq!(lower.attempts[0].attempt_id, "attempt-100");
    }

    #[test]
    fn identity_digests_include_secret_values_but_storage_redacts_them() {
        let root = scratch("secret-identity");
        let db = root.join("ledger.sqlite");
        let mut first = registration(&root);
        first.definition.definition = serde_json::json!({
            "prompt": "same",
            "secret": "alpha"
        });
        first.treatment.requested = serde_json::json!({
            "model_name": "model",
            "secret": "alpha"
        });
        let mut second = first.clone();
        second.identity.attempt_id = "attempt-2".to_string();
        second.identity.idempotency_key = "key-2".to_string();
        second.definition.definition["secret"] = serde_json::json!("beta");
        second.treatment.requested["secret"] = serde_json::json!("beta");
        let first_row = register_attempt(&db, &first).unwrap();
        let second_row = register_attempt(&db, &second).unwrap();
        assert_ne!(first_row.definition_digest, second_row.definition_digest);
        assert_ne!(first_row.treatment_digest, second_row.treatment_digest);
        let conn = Connection::open(&db).unwrap();
        let definition_json: String = conn
            .query_row(
                "SELECT definition_json FROM eval_definitions WHERE definition_digest = ?1",
                params![first_row.definition_digest],
                |row| row.get(0),
            )
            .unwrap();
        let treatment_json: String = conn
            .query_row(
                "SELECT requested_json FROM eval_treatments WHERE treatment_digest = ?1",
                params![first_row.treatment_digest],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!definition_json.contains("alpha"));
        assert!(!treatment_json.contains("alpha"));
        assert!(definition_json.contains("[REDACTED]"));
        assert!(treatment_json.contains("[REDACTED]"));
    }

    #[test]
    fn terminal_validation_rejects_missing_failures_and_invalid_scores() {
        let missing_failure = TerminalOutcome {
            status: "failed".to_string(),
            outcome: "unknown".to_string(),
            ..TerminalOutcome::default()
        };
        assert!(validate_terminal(&missing_failure)
            .unwrap_err()
            .to_string()
            .contains("failure class and code"));
        let mut denominator = missing_failure.clone();
        denominator.failure_class = Some("provider".to_string());
        denominator.failure_code = Some("timeout".to_string());
        denominator.score.successes = Some(1);
        denominator.score.sample_size = Some(1);
        assert!(validate_terminal(&denominator)
            .unwrap_err()
            .to_string()
            .contains("must not carry score fields"));
        let mut failure_metadata = TerminalOutcome {
            status: "completed".to_string(),
            outcome: "pass".to_string(),
            quality_eligible: true,
            score: ScoreFields {
                successes: Some(1),
                sample_size: Some(1),
                point: Some(1.0),
                ..ScoreFields::default()
            },
            ..TerminalOutcome::default()
        };
        failure_metadata.failure_class = Some("provider".to_string());
        assert!(validate_terminal(&failure_metadata)
            .unwrap_err()
            .to_string()
            .contains("failure metadata"));
        let mut bad_score = TerminalOutcome {
            status: "completed".to_string(),
            outcome: "fail".to_string(),
            score: ScoreFields {
                successes: Some(2),
                sample_size: Some(1),
                point: Some(1.0),
                ..ScoreFields::default()
            },
            ..TerminalOutcome::default()
        };
        assert!(validate_terminal(&bad_score)
            .unwrap_err()
            .to_string()
            .contains("must not exceed"));
        bad_score.score.successes = Some(1);
        bad_score.score.lower = Some(0.9);
        bad_score.score.upper = Some(0.8);
        bad_score.score.confidence = Some(0.95);
        bad_score.score.interval_method = Some("wilson".to_string());
        assert!(validate_terminal(&bad_score)
            .unwrap_err()
            .to_string()
            .contains("lower bound"));
        bad_score.score.lower = Some(0.0);
        bad_score.score.upper = Some(1.0);
        bad_score.usage.cost_usd = Some(-0.1);
        assert!(validate_terminal(&bad_score)
            .unwrap_err()
            .to_string()
            .contains("cost_usd"));
    }

    #[test]
    fn duplicate_artifact_links_deduplicate_and_conflicts_fail() {
        let root = scratch("artifact-dedupe");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        let mut outcome = completed(&root);
        outcome.artifacts.push(outcome.artifacts[0].clone());
        let finalized = finalize_attempt(&db, &registration, &outcome, &root, &cas).unwrap();
        assert_eq!(finalized.artifacts.len(), 1);

        let mut conflicting_registration = registration.clone();
        conflicting_registration.identity.attempt_id = "attempt-2".to_string();
        conflicting_registration.identity.idempotency_key = "key-2".to_string();
        register_attempt(&db, &conflicting_registration).unwrap();
        let mut conflicting = completed(&root);
        let mut conflicting_artifact = conflicting.artifacts[0].clone();
        conflicting_artifact.media_type = Some("application/json".to_string());
        conflicting.artifacts.push(conflicting_artifact);
        assert!(
            finalize_attempt(&db, &conflicting_registration, &conflicting, &root, &cas)
                .unwrap_err()
                .to_string()
                .contains("conflicting duplicate metadata")
        );
    }

    #[test]
    fn cas_writer_does_not_remove_another_temporary_object() {
        let root = scratch("cas-temp");
        let source = root.join("source.txt");
        let cas = root.join("cas");
        fs::write(&source, b"cas bytes").unwrap();
        let (hash, _) = hash_file(&source).unwrap();
        let object = cas_path(&cas, &hash);
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        let other_writer =
            object.with_file_name(format!(".{}.tmp-{}", &hash[2..], std::process::id()));
        fs::write(&other_writer, b"other writer").unwrap();
        copy_cas_object(&source, &cas, None).unwrap();
        assert_eq!(fs::read(&other_writer).unwrap(), b"other writer");
    }

    #[test]
    fn manifest_treatment_aliases_and_definition_metadata_are_unambiguous() {
        let root = scratch("manifest-identity");
        let db = root.join("ledger.sqlite");
        fs::write(root.join("evidence.txt"), b"evidence").unwrap();
        let manifest = serde_json::json!({
            "schema_version": IMPORT_SCHEMA,
            "definitions": [
                {"eval_id":"eval-a","definition":{"x":1}},
                {"eval_id":"eval-b","definition":{"x":1}}
            ],
            "treatments": [
                {"name":"alias-a","requested":{"model_name":"model"}},
                {"name":"alias-b","requested":{"model_name":"model"}}
            ],
            "attempts": [
                {"attempt_id":"a","idempotency_key":"ka","definition":"eval-a","treatment":"alias-a","source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,"score":{"successes":1,"sample_size":1,"point":1.0},"artifacts":[{"kind":"evidence","path":"evidence.txt"}]},
                {"attempt_id":"b","idempotency_key":"kb","definition":"eval-b","treatment":"alias-b","source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,"score":{"successes":1,"sample_size":1,"point":1.0},"artifacts":[{"kind":"evidence","path":"evidence.txt"}]}
            ]
        });
        let manifest_path = root.join("manifest.json");
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let report = import_manifest(&db, &manifest_path, &root, Some(&root.join("cas"))).unwrap();
        assert_eq!(report.imported, 2);
        let conn = Connection::open(&db).unwrap();
        let treatment_count: i64 = conn
            .query_row("SELECT count(*) FROM eval_treatments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(treatment_count, 1);
    }

    #[test]
    fn restore_rejects_overlapping_targets_before_staging() {
        let root = scratch("restore-overlap");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        finalize_attempt(&db, &registration, &completed(&root), &root, &cas).unwrap();
        let backup_dir = root.join("backup");
        backup(&db, &cas, &backup_dir).unwrap();

        let equal = root.join("equal");
        assert!(restore(&backup_dir, &equal, &equal).is_err());
        assert!(!equal.exists());
        let nested = root.join("nested");
        assert!(restore(&backup_dir, &nested.join("ledger.sqlite"), &nested).is_err());
        assert!(!nested.exists());
    }

    #[test]
    fn restore_rolls_back_first_install_when_database_install_fails() {
        let root = scratch("restore-rollback");
        let stage = root.join("stage");
        let staged_artifacts = stage.join("artifacts");
        let staged_db = stage.join("ledger.sqlite");
        fs::create_dir_all(&staged_artifacts).unwrap();
        fs::write(staged_artifacts.join("object"), b"bytes").unwrap();
        fs::write(&staged_db, b"database").unwrap();
        let artifacts = root.join("artifacts");
        let db_target = root.join("db-target");
        fs::create_dir_all(&db_target).unwrap();
        let error = install_restore_targets(
            &stage,
            &staged_db,
            &staged_artifacts,
            &db_target,
            &artifacts,
        )
        .unwrap_err();
        assert!(error.to_string().contains("installing restored database"));
        assert!(!artifacts.exists());
        assert!(db_target.is_dir());
        assert!(!stage.exists());
    }

    #[test]
    fn identical_manifest_import_reuses_terminal_attempt() {
        let root = scratch("import-reuse");
        let db = root.join("ledger.sqlite");
        fs::write(root.join("evidence.txt"), b"evidence").unwrap();
        let manifest = serde_json::json!({
            "schema_version": IMPORT_SCHEMA,
            "definitions": [{"eval_id":"eval","definition":{"x":1}}],
            "treatments": [{"name":"default","requested":{"model_name":"model","harness_name":"harness"}}],
            "attempts": [{
                "attempt_id":"a","idempotency_key":"k","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,
                "score":{"metric":"pass_rate","successes":1,"sample_size":1,"point":1.0},
                "artifacts":[{"kind":"evidence","path":"evidence.txt","media_type":"text/plain"}]
            }]
        });
        let path = root.join("manifest.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let first = import_manifest(&db, &path, &root, Some(&root.join("cas"))).unwrap();
        let second = import_manifest(&db, &path, &root, Some(&root.join("cas"))).unwrap();
        assert_eq!(first.imported, 1);
        assert_eq!(second.reused, 1);
    }

    #[test]
    fn conflicting_terminal_retry_is_rejected() {
        let root = scratch("conflict");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        let first = completed(&root);
        finalize_attempt(&db, &registration, &first, &root, &cas).unwrap();
        let mut conflict = first;
        conflict.outcome = "fail".to_string();
        assert!(finalize_attempt(&db, &registration, &conflict, &root, &cas).is_err());
    }

    #[test]
    fn cas_uri_lookup_and_corruption_are_visible_to_verify() {
        let root = scratch("cas-verify");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        let finalized =
            finalize_attempt(&db, &registration, &completed(&root), &root, &cas).unwrap();
        let uri = finalized.artifacts[0].cas_uri.clone();
        let resolved = resolve_artifact_uri(&db, &cas, &uri).unwrap();
        assert!(resolved.exists());
        fs::write(&resolved, b"corrupted").unwrap();
        let report = verify(&db, Some(&cas)).unwrap();
        assert!(!report.ok);
        assert_eq!(report.corrupt_objects.len(), 1);
    }

    #[test]
    fn online_backup_and_clean_restore_preserve_attempts() {
        let root = scratch("backup-restore");
        let db = root.join("ledger.sqlite");
        let cas = root.join("cas");
        let registration = registration(&root);
        register_attempt(&db, &registration).unwrap();
        finalize_attempt(&db, &registration, &completed(&root), &root, &cas).unwrap();
        let mut writer = Connection::open(&db).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        let pending = writer.transaction().unwrap();
        pending
            .execute(
                "UPDATE eval_attempts SET updated_at_unix_ms = updated_at_unix_ms + 1 WHERE attempt_id = ?1",
                params!["attempt-1"],
            )
            .unwrap();
        let backup_dir = root.join("backup");
        backup(&db, &cas, &backup_dir).unwrap();
        pending.commit().unwrap();
        let restored = root.join("restored");
        let report = restore(
            &backup_dir,
            &restored.join("ledger.sqlite"),
            &restored.join("artifacts"),
        )
        .unwrap();
        assert_eq!(report.attempts, 1);
        assert_eq!(
            show_attempt(&restored.join("ledger.sqlite"), "attempt-1")
                .unwrap()
                .artifacts
                .len(),
            1
        );
    }
}
