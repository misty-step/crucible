use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, TransactionBehavior};

use super::super::attempts::terminal_update_tx;
use super::super::model::{AttemptRegistration, TerminalOutcome};
use crate::run_store::{now_unix_ms, open_initialized, validate_db_write_path};

/// Mark stale registrations and expired execution leases as lost.
pub(crate) fn reconcile_stale_attempts(db_path: &Path, cutoff_unix_ms: i64) -> Result<usize> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin stale-attempt reconciliation")?;
    let now = now_unix_ms()?;
    let mut statement = tx.prepare(
        "SELECT json_object(
             'identity', json_object(
                 'attempt_id', a.attempt_id, 'idempotency_key', a.idempotency_key,
                 'source', a.source, 'benchmark_id', a.benchmark_id, 'task_id', a.task_id
             ),
             'definition', json_object(
                 'eval_id', d.eval_id, 'schema_version', d.schema_version,
                 'definition', json(d.definition_json), 'source_repo', d.source_repo,
                 'source_revision', d.source_revision
             ),
             'treatment', json_object(
                 'model_provider', t.model_provider, 'model_name', t.model_name,
                 'reasoning_effort', t.reasoning_effort, 'harness_name', t.harness_name,
                 'harness_version', t.harness_version, 'composition', t.composition,
                 'requested', json(t.requested_json)
             )
         )
         FROM eval_attempts AS a
         JOIN eval_definitions AS d ON d.definition_digest = a.definition_digest
         JOIN eval_treatments AS t ON t.treatment_digest = a.treatment_digest
         WHERE a.status = 'registered' AND a.updated_at_unix_ms <= ?1
           AND (
               NOT EXISTS (
                   SELECT 1 FROM eval_attempt_events AS e
                   WHERE e.attempt_id = a.attempt_id AND e.status = 'executing'
               )
               OR EXISTS (
                   SELECT 1 FROM eval_attempt_events AS e
                   WHERE e.attempt_id = a.attempt_id AND e.status = 'executing'
                     AND COALESCE(
                         CAST(json_extract(
                             e.detail_json,
                             '$.lease_expires_at_unix_ms'
                         ) AS INTEGER),
                         e.created_at_unix_ms
                     ) <= ?2
               )
           )
         ORDER BY a.attempt_id",
    )?;
    let registrations = statement
        .query_map(params![cutoff_unix_ms, now], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let changed_rows = registrations.len();
    let outcome = TerminalOutcome {
        status: "lost".to_string(),
        outcome: "unknown".to_string(),
        quality_eligible: false,
        failure_class: Some("infrastructure".to_string()),
        failure_code: Some("stale_attempt".to_string()),
        retryable: Some(true),
        ..TerminalOutcome::default()
    };
    for raw in registrations {
        let registration: AttemptRegistration =
            serde_json::from_str(&raw).context("parsing stale attempt registration")?;
        terminal_update_tx(&tx, &registration, &outcome, &[], now)?;
    }
    tx.commit().context("commit stale-attempt reconciliation")?;
    Ok(changed_rows)
}

#[cfg(test)]
mod tests;
