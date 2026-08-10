use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::params;
use serde_json::Value;

use super::super::attempts::next_event_sequence;
use super::super::model::{canonical_json, parse_json};
use crate::run_store::{now_unix_ms, open_initialized, validate_db_write_path};

/// Mark stale registered attempts as lost without deleting evidence.
pub(crate) fn reconcile_stale_attempts(db_path: &Path, cutoff_unix_ms: i64) -> Result<usize> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    let tx = conn
        .transaction()
        .context("begin stale-attempt reconciliation")?;
    let mut changed_rows = 0usize;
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
    let now = now_unix_ms()?;
    for (attempt_id, raw) in &rows {
        let mut value = parse_json(raw, "registered attempt record")?;
        if let Some(object) = value.as_object_mut() {
            object.insert("status".to_string(), Value::String("lost".to_string()));
            object.insert("outcome".to_string(), Value::String("unknown".to_string()));
            object.insert("quality_eligible".to_string(), Value::Bool(false));
            object.insert(
                "failure_class".to_string(),
                Value::String("infrastructure".to_string()),
            );
            object.insert(
                "failure_code".to_string(),
                Value::String("stale_attempt".to_string()),
            );
            object.insert("retryable".to_string(), Value::Bool(true));
        }
        let (value, digest) = canonical_json(&value, "lost attempt record")?;
        let changed = tx.execute(
            "UPDATE eval_attempts SET record_digest=?1, status='lost', outcome='unknown',
                 quality_eligible=0, failure_class='infrastructure',
                 failure_code='stale_attempt', retryable=1, record_json=?2,
                 updated_at_unix_ms=?3 WHERE attempt_id=?4
                 AND status = 'registered'",
            params![digest, serde_json::to_string(&value)?, now, attempt_id],
        )?;
        if changed == 0 {
            continue;
        }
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
                    "outcome": "unknown",
                    "quality_eligible": false,
                }))?,
                now
            ],
        )?;
        changed_rows += changed;
    }
    tx.commit().context("commit stale-attempt reconciliation")?;
    Ok(changed_rows)
}
