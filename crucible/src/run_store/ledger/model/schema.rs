use anyhow::{Context, Result};
use rusqlite::Connection;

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
