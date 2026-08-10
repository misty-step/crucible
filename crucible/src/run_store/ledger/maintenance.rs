use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::artifacts::{artifacts_root, cas_path, copy_cas_object, hash_file, verify_object};
use super::attempts::next_event_sequence;
use super::model::{
    canonical_digest, canonical_json, canonical_value, definition_material, digest_uri,
    is_terminal_status, normalize_digest, parse_json, treatment_material, validate_terminal,
    ArtifactReference, AttemptRecordEnvelope, NormalizedDefinition, RequestedTreatment,
    TerminalOutcome, VerifyReport,
};
use super::query::query_artifact_references;
use super::{BACKUP_SCHEMA, CAS_TEMP_COUNTER, SCHEMA_VERSION};
use crate::run_store::{now_unix_ms, open_initialized};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupDatabase {
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BackupArtifact {
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
    media_type: String,
    cas_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BackupManifest {
    schema_version: String,
    database: BackupDatabase,
    pub(super) artifacts: Vec<BackupArtifact>,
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
/// Mark stale registered attempts as lost without deleting evidence.
pub(crate) fn reconcile_stale_attempts(db_path: &Path, cutoff_unix_ms: i64) -> Result<usize> {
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
fn foreign_key_violations(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare("PRAGMA foreign_key_check")?;
    let rows = statement.query_map([], |row| {
        let table: String = row.get(0)?;
        let rowid: Option<i64> = row.get(1)?;
        let parent: String = row.get(2)?;
        let foreign_key: i64 = row.get(3)?;
        Ok(format!(
            "table={table} rowid={} parent={parent} foreign_key={foreign_key}",
            rowid.map_or_else(|| "null".to_string(), |value| value.to_string())
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn verify_attempt_events(
    conn: &Connection,
    attempt_id: &str,
    attempt_status: &str,
    attempt_outcome: &str,
    attempt_quality_eligible: bool,
    record_digest: &str,
    findings: &mut Vec<String>,
) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT event_id, sequence, status, detail_json
         FROM eval_attempt_events WHERE attempt_id = ?1 ORDER BY sequence",
    )?;
    let rows = statement
        .query_map(params![attempt_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        findings.push(format!(
            "attempt {attempt_id}: lifecycle event history is empty"
        ));
    }

    let mut executing_seen = false;
    let mut terminal_seen = false;
    for (index, (event_id, sequence, status, detail_json)) in rows.iter().enumerate() {
        if *sequence != index as i64 {
            findings.push(format!(
                "attempt {attempt_id}: lifecycle event {event_id} sequence {sequence} is not contiguous from zero"
            ));
        }
        let detail = match parse_json(detail_json, "event detail") {
            Ok(detail) => Some(detail),
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: lifecycle event {event_id} has invalid detail JSON: {error:#}"
                ));
                None
            }
        };
        if index == 0 && status != "registered" {
            findings.push(format!(
                "attempt {attempt_id}: first lifecycle event is {status}, not registered"
            ));
        }
        if terminal_seen {
            findings.push(format!(
                "attempt {attempt_id}: lifecycle event {event_id} occurs after a terminal event"
            ));
        }
        match status.as_str() {
            "registered" => {
                if index != 0 {
                    findings.push(format!(
                        "attempt {attempt_id}: registration event {event_id} is not first"
                    ));
                }
            }
            "executing" => {
                if index != 1 || executing_seen {
                    findings.push(format!(
                        "attempt {attempt_id}: executing event {event_id} is out of order"
                    ));
                }
                executing_seen = true;
            }
            status if is_terminal_status(status) => {
                terminal_seen = true;
                if status != attempt_status {
                    findings.push(format!(
                        "attempt {attempt_id}: terminal event {event_id} status {status} does not match attempt status {attempt_status}"
                    ));
                }
                if is_terminal_status(attempt_status) {
                    let matches_attempt = detail
                        .as_ref()
                        .and_then(Value::as_object)
                        .and_then(|detail| {
                            Some(
                                detail.get("record_digest")?.as_str()? == record_digest
                                    && detail.get("outcome")?.as_str()? == attempt_outcome
                                    && detail.get("quality_eligible")?.as_bool()?
                                        == attempt_quality_eligible,
                            )
                        })
                        .unwrap_or(false);
                    if !matches_attempt {
                        findings.push(format!(
                            "attempt {attempt_id}: terminal event {event_id} detail does not match the attempt record"
                        ));
                    }
                }
            }
            _ => findings.push(format!(
                "attempt {attempt_id}: lifecycle event {event_id} has unexpected status {status}"
            )),
        }
    }
    if is_terminal_status(attempt_status) && !terminal_seen {
        findings.push(format!(
            "attempt {attempt_id}: terminal attempt has no terminal lifecycle event"
        ));
    }
    Ok(())
}

fn logical_corruptions(conn: &Connection) -> Result<Vec<String>> {
    let mut findings = Vec::new();
    let mut definitions = conn.prepare(
        "SELECT definition_digest, eval_id, schema_version, source_repo,
                source_revision, definition_json
         FROM eval_definitions ORDER BY definition_digest",
    )?;
    let definition_rows = definitions.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    for row in definition_rows {
        let (digest, eval_id, schema_version, source_repo, source_revision, raw) = row?;
        let definition = match parse_json(&raw, "stored definition") {
            Ok(definition) => definition,
            Err(error) => {
                findings.push(format!("definition {digest}: invalid JSON: {error:#}"));
                continue;
            }
        };
        let material = NormalizedDefinition {
            eval_id,
            schema_version,
            definition,
            source_repo,
            source_revision,
        };
        match definition_material(&material) {
            Ok((computed, _)) if computed == digest => {}
            Ok((computed, _)) => findings.push(format!(
                "definition {digest}: digest mismatch (computed {computed})"
            )),
            Err(error) => findings.push(format!(
                "definition {digest}: digest recomputation failed: {error:#}"
            )),
        }
    }

    let mut treatments = conn.prepare(
        "SELECT treatment_digest, model_provider, model_name, reasoning_effort,
                harness_name, harness_version, composition, requested_json
         FROM eval_treatments ORDER BY treatment_digest",
    )?;
    let treatment_rows = treatments.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(7)?,
        ))
    })?;
    for row in treatment_rows {
        let (
            digest,
            model_provider,
            model_name,
            reasoning_effort,
            harness_name,
            harness_version,
            composition,
            raw,
        ) = row?;
        let requested = match parse_json(&raw, "stored requested treatment") {
            Ok(requested) => requested,
            Err(error) => {
                findings.push(format!("treatment {digest}: invalid JSON: {error:#}"));
                continue;
            }
        };
        let material = RequestedTreatment {
            model_provider,
            model_name,
            reasoning_effort,
            harness_name,
            harness_version,
            composition,
            requested,
        };
        match treatment_material(&material) {
            Ok((computed, _)) if computed == digest => {}
            Ok((computed, _)) => findings.push(format!(
                "treatment {digest}: digest mismatch (computed {computed})"
            )),
            Err(error) => findings.push(format!(
                "treatment {digest}: digest recomputation failed: {error:#}"
            )),
        }
    }
    let mut attempts = conn.prepare(
        "SELECT attempt_id, idempotency_key, definition_digest, treatment_digest,
                status, source, benchmark_id, task_id, record_digest, record_json,
                outcome, quality_eligible,
                json_object(
                    'status', status, 'outcome', outcome,
                    'quality_eligible', CASE WHEN quality_eligible != 0 THEN json('true') ELSE json('false') END,
                    'failure_class', failure_class, 'failure_code', failure_code,
                    'retryable', CASE WHEN retryable IS NULL THEN NULL WHEN retryable != 0 THEN json('true') ELSE json('false') END,
                    'observed_model_provider', observed_model_provider,
                    'observed_model_name', observed_model_name,
                    'observed_reasoning_effort', observed_reasoning_effort,
                    'observed_harness_name', observed_harness_name,
                    'observed_harness_version', observed_harness_version,
                    'observed_composition', observed_composition,
                    'score', json_object(
                        'metric', score_metric, 'successes', successes,
                        'sample_size', sample_size, 'point', point,
                        'lower', lower, 'upper', upper, 'confidence', confidence,
                        'interval_method', interval_method
                    ),
                    'usage', json_object(
                        'input_tokens', input_tokens, 'cache_tokens', cache_tokens,
                        'output_tokens', output_tokens, 'cost_usd', cost_usd,
                        'latency_ms', latency_ms
                    ),
                    'decision', decision, 'started_at', started_at, 'finished_at', finished_at
                )
         FROM eval_attempts ORDER BY attempt_id",
    )?;
    let attempt_rows = attempts
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, String>(12)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(attempts);
    for (
        attempt_id,
        idempotency_key,
        definition_digest,
        treatment_digest,
        status,
        source,
        benchmark_id,
        task_id,
        stored_digest,
        raw,
        outcome,
        quality_eligible,
        projection_json,
    ) in attempt_rows
    {
        let quality_eligible = quality_eligible != 0;
        let record = match parse_json(&raw, "stored attempt record") {
            Ok(record) => record,
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: invalid record JSON: {error:#}"
                ));
                verify_attempt_events(
                    conn,
                    &attempt_id,
                    &status,
                    &outcome,
                    quality_eligible,
                    &stored_digest,
                    &mut findings,
                )?;
                continue;
            }
        };
        match canonical_digest(&record, "stored attempt record") {
            Ok(computed) if computed == stored_digest => {}
            Ok(computed) => findings.push(format!(
                "attempt {attempt_id}: record digest mismatch (computed {computed})"
            )),
            Err(error) => findings.push(format!(
                "attempt {attempt_id}: record digest recomputation failed: {error:#}"
            )),
        }
        let envelope: AttemptRecordEnvelope = match serde_json::from_value(record.clone()) {
            Ok(envelope) => envelope,
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: invalid record envelope: {error:#}"
                ));
                verify_attempt_events(
                    conn,
                    &attempt_id,
                    &status,
                    &outcome,
                    quality_eligible,
                    &stored_digest,
                    &mut findings,
                )?;
                continue;
            }
        };
        for (field, actual, expected) in [
            (
                "attempt_id",
                envelope.attempt_id.as_str(),
                attempt_id.as_str(),
            ),
            (
                "idempotency_key",
                envelope.idempotency_key.as_str(),
                idempotency_key.as_str(),
            ),
            (
                "definition_digest",
                envelope.definition_digest.as_str(),
                definition_digest.as_str(),
            ),
            (
                "treatment_digest",
                envelope.treatment_digest.as_str(),
                treatment_digest.as_str(),
            ),
            ("source", envelope.source.as_str(), source.as_str()),
            (
                "benchmark_id",
                envelope.benchmark_id.as_str(),
                benchmark_id.as_str(),
            ),
        ] {
            if actual != expected {
                findings.push(format!(
                    "attempt {attempt_id}: record envelope {field} does not match eval_attempts"
                ));
            }
        }
        if envelope.task_id != task_id {
            findings.push(format!(
                "attempt {attempt_id}: record envelope task_id does not match eval_attempts"
            ));
        }

        let actual_terminal: Option<TerminalOutcome> = match serde_json::from_str(&projection_json)
        {
            Ok(value) => Some(value),
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: invalid stored projection: {error:#}"
                ));
                None
            }
        };
        if let Some(expected_terminal) = envelope.terminal.as_ref() {
            if let Err(error) = validate_terminal(expected_terminal) {
                findings.push(format!(
                    "attempt {attempt_id}: invalid terminal projection: {error:#}"
                ));
            }
            if let Some(mut actual_terminal) = actual_terminal.clone() {
                actual_terminal.artifacts = expected_terminal.artifacts.clone();
                actual_terminal.judge_calibration_status =
                    expected_terminal.judge_calibration_status.clone();
                actual_terminal.missing_artifacts = expected_terminal.missing_artifacts.clone();
                if actual_terminal != *expected_terminal {
                    findings.push(format!(
                        "attempt {attempt_id}: duplicated terminal projection does not match record JSON"
                    ));
                }
            }
        } else {
            if status != "registered" && status != "lost" {
                findings.push(format!(
                    "attempt {attempt_id}: terminal projection missing for status {status}"
                ));
            }
            let expected_flat = TerminalOutcome {
                status: envelope.status.clone().unwrap_or_default(),
                outcome: envelope.outcome.clone().unwrap_or_default(),
                quality_eligible: envelope.quality_eligible.unwrap_or(false),
                failure_class: envelope.failure_class.clone(),
                failure_code: envelope.failure_code.clone(),
                retryable: envelope.retryable,
                observed_model_provider: envelope.observed_model_provider.clone(),
                observed_model_name: envelope.observed_model_name.clone(),
                observed_reasoning_effort: envelope.observed_reasoning_effort.clone(),
                observed_harness_name: envelope.observed_harness_name.clone(),
                observed_harness_version: envelope.observed_harness_version.clone(),
                observed_composition: envelope.observed_composition.clone(),
                judge_calibration_status: envelope.judge_calibration_status.clone(),
                score: envelope.score.clone(),
                usage: envelope.usage.clone(),
                decision: envelope.decision.clone(),
                started_at: envelope.started_at.clone(),
                finished_at: envelope.finished_at.clone(),
                ..TerminalOutcome::default()
            };
            if actual_terminal.as_ref() != Some(&expected_flat) {
                findings.push(format!(
                    "attempt {attempt_id}: flat record projection does not match eval_attempts"
                ));
            }
            if is_terminal_status(&status) {
                if let Err(error) = validate_terminal(&expected_flat) {
                    findings.push(format!(
                        "attempt {attempt_id}: invalid terminal projection: {error:#}"
                    ));
                }
            }
        }

        let mut expected_artifacts = envelope.artifacts.clone();
        let mut actual_artifacts = match query_artifact_references(conn, &attempt_id) {
            Ok(value) => value,
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: invalid linked artifact set: {error:#}"
                ));
                Vec::new()
            }
        };
        let artifact_key = |artifact: &ArtifactReference| {
            (
                artifact.kind.clone(),
                artifact.sha256.clone(),
                artifact.source_name.clone(),
                artifact.size_bytes,
                artifact.media_type.clone(),
                artifact.cas_uri.clone(),
                artifact.required,
            )
        };
        expected_artifacts.sort_by_key(artifact_key);
        actual_artifacts.sort_by_key(artifact_key);
        if actual_artifacts != expected_artifacts {
            findings.push(format!(
                "attempt {attempt_id}: linked artifact set does not match record JSON"
            ));
        }
        verify_attempt_events(
            conn,
            &attempt_id,
            &status,
            &outcome,
            quality_eligible,
            &stored_digest,
            &mut findings,
        )?;
    }
    Ok(findings)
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
        let object = match cas_path(&root, hash) {
            Ok(path) => path,
            Err(error) => {
                corrupt.push(format!("{hash}: {error:#}"));
                continue;
            }
        };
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
        if expected_size < 0 {
            corrupt.push(format!("{hash}: artifact size is negative"));
            continue;
        }
        if let Err(error) = verify_object(&object, hash, expected_size as u64) {
            corrupt.push(format!("{hash}: {error}"));
        }
    }
    let found = scan_cas_objects(&root)?;
    let orphan_objects = found.difference(&hashes).cloned().collect::<Vec<_>>();
    let corrupt_records = logical_corruptions(&conn)?;
    let fk_violations = foreign_key_violations(&conn)?;
    let ok = integrity == "ok"
        && missing.is_empty()
        && corrupt.is_empty()
        && corrupt_records.is_empty()
        && fk_violations.is_empty()
        && orphan_objects.is_empty();
    Ok(VerifyReport {
        schema_version: SCHEMA_VERSION,
        db: db_path.display().to_string(),
        artifacts_root: root.display().to_string(),
        database_integrity: integrity,
        checked_artifacts: hashes.len(),
        missing_objects: missing,
        corrupt_objects: corrupt,
        corrupt_records,
        orphan_objects,
        foreign_key_violations: fk_violations,
        ok,
    })
}
fn fsync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    OpenOptions::new()
        .read(true)
        .open(parent)
        .with_context(|| format!("opening parent directory {} for sync", parent.display()))?
        .sync_all()
        .with_context(|| format!("syncing parent directory {}", parent.display()))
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
    fsync_parent(path)?;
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

/// Allocate a unique backup staging path under the destination parent.
pub(super) fn backup_stage_path(parent: &Path, out: &Path) -> PathBuf {
    let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{}.staging-{}-{nonce}",
        out.file_name().and_then(|v| v.to_str()).unwrap_or("backup"),
        std::process::id()
    ))
}

/// Create an immutable backup directory using SQLite's online backup API.
pub(crate) fn backup(db_path: &Path, artifacts_root: &Path, out: &Path) -> Result<BackupReport> {
    if out.exists() {
        bail!("backup target {} already exists", out.display())
    }
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = backup_stage_path(parent, out);
    let mut owns_stage = false;
    let result = (|| -> Result<BackupReport> {
        fs::create_dir(&stage)?;
        owns_stage = true;
        fs::create_dir(stage.join("artifacts"))?;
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
            let source = cas_path(artifacts_root, &hash)?;
            copy_cas_object(&source, &stage.join("artifacts"), Some(&hash), Some(size))?;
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
        owns_stage = false;
        if let Err(error) = fsync_parent(out) {
            let _ = fs::remove_dir_all(out);
            let _ = fsync_parent(out);
            return Err(error);
        }
        Ok(BackupReport {
            schema_version: BACKUP_SCHEMA,
            backup: out.display().to_string(),
            database_sha256: manifest.database.sha256,
            artifacts: manifest.artifacts.len(),
            manifest_sha256,
        })
    })();
    if result.is_err() && owns_stage {
        let _ = fs::remove_dir_all(&stage);
        let _ = fsync_parent(&stage);
    }
    result
}

pub(super) fn load_backup(backup: &Path) -> Result<(BackupManifest, PathBuf)> {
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
fn manifest_artifact_hashes(manifest: &BackupManifest) -> Result<BTreeSet<String>> {
    manifest
        .artifacts
        .iter()
        .map(|artifact| normalize_digest(&artifact.sha256, "backup artifact sha256"))
        .collect()
}

fn validate_database_against_manifest(db_path: &Path, manifest: &BackupManifest) -> Result<()> {
    let (actual_hash, actual_size) = hash_file(db_path)?;
    let expected_hash = normalize_digest(&manifest.database.sha256, "backup database sha256")?;
    if actual_hash != expected_hash || actual_size != manifest.database.size_bytes {
        bail!("database bytes do not match backup manifest")
    }
    let conn = Connection::open(db_path)?;
    if database_integrity(&conn)? != "ok" {
        bail!("database failed integrity verification")
    }
    if referenced_hashes(&conn)? != manifest_artifact_hashes(manifest)? {
        bail!("database artifact references do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        let (size, media_type, cas_uri): (i64, String, String) = conn.query_row(
            "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if u64::try_from(size).unwrap_or(0) != artifact.size_bytes
            || media_type != artifact.media_type
            || cas_uri != artifact.cas_uri
        {
            bail!("database artifact metadata does not match backup manifest")
        }
    }
    Ok(())
}

fn validate_artifacts_against_manifest(
    artifacts_root: &Path,
    manifest: &BackupManifest,
) -> Result<()> {
    if fs::symlink_metadata(artifacts_root)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("restore artifact target must not be a symlink")
    }
    if !artifacts_root.is_dir() {
        bail!("restore artifact target is not a directory")
    }
    for entry in fs::read_dir(artifacts_root)? {
        let entry = entry?;
        if entry.file_name() != "sha256" {
            bail!("existing artifacts contain an unrelated target")
        }
    }
    if scan_cas_objects(artifacts_root)? != manifest_artifact_hashes(manifest)? {
        bail!("existing artifacts do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        verify_object(
            &cas_path(artifacts_root, &hash)?,
            &hash,
            artifact.size_bytes,
        )?;
    }
    Ok(())
}

fn restore_report(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    manifest: &BackupManifest,
) -> Result<RestoreReport> {
    let attempts =
        Connection::open(db_path)?.query_row("SELECT count(*) FROM eval_attempts", [], |row| {
            row.get::<_, i64>(0)
        })?;
    Ok(RestoreReport {
        schema_version: BACKUP_SCHEMA,
        backup: backup.display().to_string(),
        db: db_path.display().to_string(),
        artifacts_root: artifacts_root.display().to_string(),
        attempts: usize::try_from(attempts).context("restored attempt count exceeds usize")?,
        artifacts: manifest.artifacts.len(),
    })
}

/// Restore a verified backup into absent targets, or complete a matching partial install.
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

fn install_staged_artifact_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() {
            bail!("staged restore artifacts must not contain symlinks")
        }
        if metadata.is_dir() {
            fs::create_dir(&target_path).with_context(|| {
                format!(
                    "creating restored artifact directory {}",
                    target_path.display()
                )
            })?;
            install_staged_artifact_tree(&source_path, &target_path)?;
        } else if metadata.is_file() {
            fs::hard_link(&source_path, &target_path).with_context(|| {
                format!("installing restored artifact {}", target_path.display())
            })?;
            fsync_parent(&target_path)?;
        } else {
            bail!(
                "staged restore artifact {} is not a regular file",
                source_path.display()
            )
        }
    }
    Ok(())
}

fn install_restore_targets_selected_inner<F: FnOnce()>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
    before_install: F,
) -> Result<()> {
    let db_stage = staged_db
        .parent()
        .context("staged restore database has no parent")?;
    let artifacts_stage = staged_artifacts
        .parent()
        .context("staged restore artifacts have no parent")?;
    let mut installed_artifacts = false;
    let mut installed_db = false;
    let result = (|| -> Result<()> {
        before_install();
        if install_artifacts {
            fs::create_dir(artifacts_root).context("creating restored artifact root")?;
            installed_artifacts = true;
            install_staged_artifact_tree(staged_artifacts, artifacts_root)?;
            fsync_parent(artifacts_root)?;
        }
        if install_db {
            fs::hard_link(staged_db, db_path).context("installing restored database")?;
            installed_db = true;
            fsync_parent(db_path)?;
        }
        fs::remove_dir_all(db_stage).context("removing database restore staging")?;
        if artifacts_stage != db_stage {
            fs::remove_dir_all(artifacts_stage).context("removing artifact restore staging")?;
        }
        fsync_parent(db_stage)?;
        if artifacts_stage != db_stage {
            fsync_parent(artifacts_stage)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            if installed_db {
                let _ = fs::remove_file(db_path);
                let _ = fsync_parent(db_path);
            }
            if installed_artifacts {
                let _ = fs::remove_dir_all(artifacts_root);
                let _ = fsync_parent(artifacts_root);
            }
            let _ = fs::remove_dir_all(db_stage);
            let _ = fs::remove_dir_all(artifacts_stage);
            let _ = fsync_parent(db_stage);
            if artifacts_stage != db_stage {
                let _ = fsync_parent(artifacts_stage);
            }
            Err(error)
        }
    }
}

pub(super) fn install_restore_targets_selected(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
) -> Result<()> {
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        install_db,
        install_artifacts,
        || {},
    )
}

#[cfg(test)]
pub(super) fn install_restore_targets_selected_with_hook<F: FnOnce()>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
    before_install: F,
) -> Result<()> {
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        install_db,
        install_artifacts,
        before_install,
    )
}
pub(super) fn restore_stage_paths(db_parent: &Path, artifacts_parent: &Path) -> (PathBuf, PathBuf) {
    let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    (
        db_parent.join(format!(
            ".restore-db-staging-{}-{nonce}",
            std::process::id()
        )),
        artifacts_parent.join(format!(
            ".restore-artifacts-staging-{}-{nonce}",
            std::process::id()
        )),
    )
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
    let db_meta = fs::symlink_metadata(db_path).ok();
    let artifacts_meta = fs::symlink_metadata(artifacts_root).ok();
    if db_meta
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_symlink())
        || artifacts_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_symlink())
    {
        bail!("restore targets must not be symlinks")
    }
    let (manifest, backup_db) = load_backup(backup)?;
    validate_database_against_manifest(&backup_db, &manifest)?;
    validate_artifacts_against_manifest(&backup.join("artifacts"), &manifest)?;

    let db_exists = db_meta.is_some();
    let artifacts_exist = artifacts_meta.is_some();
    if db_exists {
        validate_database_against_manifest(db_path, &manifest)
            .context("existing restore database does not match backup")?;
    }
    if artifacts_exist {
        validate_artifacts_against_manifest(artifacts_root, &manifest)
            .context("existing restore artifacts do not match backup")?;
    }
    if db_exists && artifacts_exist {
        return restore_report(backup, db_path, artifacts_root, &manifest);
    }

    let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let artifact_parent = artifacts_root.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(artifact_parent)?;
    let (db_stage, artifacts_stage) = restore_stage_paths(parent, artifact_parent);
    let install_db = !db_exists;
    let install_artifacts = !artifacts_exist;
    let result = (|| -> Result<RestoreReport> {
        fs::create_dir_all(&db_stage)?;
        let staged_artifacts = artifacts_stage.join("artifacts");
        fs::create_dir_all(&staged_artifacts)?;
        let staged_db = db_stage.join("ledger.sqlite");
        fs::copy(&backup_db, &staged_db)?;
        for artifact in &manifest.artifacts {
            let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
            let source = cas_path(&backup.join("artifacts"), &hash)?;
            copy_cas_object(
                &source,
                &staged_artifacts,
                Some(&hash),
                Some(artifact.size_bytes),
            )?;
        }
        let staged_report = verify(&staged_db, Some(&staged_artifacts))?;
        if !staged_report.ok
            || !staged_report.missing_objects.is_empty()
            || !staged_report.corrupt_objects.is_empty()
        {
            bail!(
                "staged restore failed integrity verification: records={:?}, foreign_keys={:?}",
                staged_report.corrupt_records,
                staged_report.foreign_key_violations
            )
        }
        install_restore_targets_selected(
            &staged_db,
            &staged_artifacts,
            db_path,
            artifacts_root,
            install_db,
            install_artifacts,
        )?;
        let final_report = verify(db_path, Some(artifacts_root))?;
        if !final_report.ok {
            bail!(
                "restored ledger failed final integrity verification: records={:?}, foreign_keys={:?}",
                final_report.corrupt_records,
                final_report.foreign_key_violations
            )
        }
        restore_report(backup, db_path, artifacts_root, &manifest)
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if install_db {
                let _ = fs::remove_file(db_path);
                let _ = fsync_parent(db_path);
            }
            if install_artifacts {
                let _ = fs::remove_dir_all(artifacts_root);
                let _ = fsync_parent(artifacts_root);
            }
            let _ = fs::remove_dir_all(&db_stage);
            let _ = fs::remove_dir_all(&artifacts_stage);
            let _ = fsync_parent(&db_stage);
            let _ = fsync_parent(&artifacts_stage);
            Err(error)
        }
    }
}
