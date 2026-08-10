use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde_json::Value;

use super::artifacts::{cas_path, verify_object};
use super::model::{
    bool_i64, normalize_digest, parse_json, ArtifactReference, AttemptDetail, AttemptEvent,
    AttemptList, AttemptListFilter, AttemptSummary,
};
use super::{CAS_SCHEME, SCHEMA_VERSION};
use crate::run_store::open_initialized;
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
        observed_model: row.get(27)?,
        harness: row.get(7)?,
        observed_harness: row.get(28)?,
        composition: row.get(21)?,
        observed_composition: row.get(29)?,
        source: row.get(8)?,
        benchmark_id: row.get(9)?,
        task_id: row.get(10)?,
        quality_eligible: quality != 0,
        status: row.get(12)?,
        outcome: row.get(13)?,
        failure_class: row.get(14)?,
        failure_code: row.get(15)?,
        retryable: row.get::<_, Option<i64>>(16)?.map(|value| value != 0),
        judge_calibration_status: row.get(30)?,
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
    t.model_name,
    t.harness_name, a.source,
    a.benchmark_id, a.task_id, a.quality_eligible, a.status, a.outcome,
    a.failure_class, a.failure_code, a.retryable, a.started_at, a.finished_at,
    a.created_at_unix_ms, a.updated_at_unix_ms,
    t.composition, a.point, a.cost_usd,
    a.decision, d.source_repo, d.source_revision,
    a.observed_model_name, a.observed_harness_name, a.observed_composition,
    json_extract(a.record_json, '$.terminal.judge_calibration_status')
    FROM eval_attempts a
    JOIN eval_definitions d ON d.definition_digest = a.definition_digest
    JOIN eval_treatments t ON t.treatment_digest = a.treatment_digest";
const ATTEMPT_TIME_MS_SQL: &str = "COALESCE(CAST(strftime('%s', a.started_at) AS INTEGER) * 1000 + CAST(substr(strftime('%f', a.started_at), 4, 3) AS INTEGER), a.created_at_unix_ms)";

/// Query normalized attempts using every public list filter.
pub(crate) fn list_attempts(db_path: &Path, filter: &AttemptListFilter) -> Result<AttemptList> {
    use rusqlite::types::Value as SqlValue;

    let conn = open_initialized(db_path)?;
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
        sql.push_str(" AND t.model_name = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.observed_model {
        sql.push_str(" AND a.observed_model_name = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.harness {
        sql.push_str(" AND t.harness_name = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.observed_harness {
        sql.push_str(" AND a.observed_harness_name = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.composition {
        sql.push_str(" AND t.composition = ?");
        values.push(SqlValue::Text(value.clone()));
    }
    if let Some(value) = &filter.observed_composition {
        sql.push_str(" AND a.observed_composition = ?");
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

pub(crate) fn query_artifact_references(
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
    let conn = open_initialized(db_path)?;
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
    let mut event_statement = conn.prepare(
        "SELECT event_id, sequence, status, detail_json, created_at_unix_ms
         FROM eval_attempt_events WHERE attempt_id = ?1 ORDER BY sequence",
    )?;
    let event_rows = event_statement
        .query_map(params![attempt_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let events = event_rows
        .into_iter()
        .map(|(event_id, sequence, status, detail, created_at_unix_ms)| {
            Ok(AttemptEvent {
                event_id,
                sequence,
                status,
                detail: parse_json(&detail, "event detail")
                    .with_context(|| format!("attempt {attempt_id} event {event_id}"))?,
                created_at_unix_ms,
            })
        })
        .collect::<Result<Vec<_>>>()?;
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
    let conn = open_initialized(db_path)?;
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
    let path = cas_path(artifacts_root, &digest)?;
    verify_object(
        &path,
        &digest,
        u64::try_from(size).context("artifact size is negative")?,
    )?;
    Ok(path)
}
