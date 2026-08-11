use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::artifacts::{
    artifacts_root, media_types_compatible, resolve_object, scan_cas_objects_no_follow,
};
#[cfg(target_os = "linux")]
use super::super::artifacts::{resolve_open_object, scan_open_cas_objects_no_follow};
use super::super::model::{
    definition_material, digest_uri, is_terminal_status, parse_json, treatment_material,
    validate_terminal, ArtifactReference, AttemptRecordEnvelope, NormalizedDefinition,
    RequestedTreatment, TerminalOutcome, VerifyReport,
};

use super::super::query::query_artifact_references;
use super::super::SCHEMA_VERSION;

pub(super) fn database_integrity(conn: &Connection) -> Result<String> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .context("checking SQLite integrity")
}

pub(super) fn referenced_hashes(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare("SELECT sha256 FROM eval_artifacts ORDER BY sha256")?;
    let hashes = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok(hashes)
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
fn verify_registered_projection(
    attempt_id: &str,
    outcome: &str,
    quality_eligible: bool,
    envelope: &AttemptRecordEnvelope,
    actual_projection: Option<&Value>,
    actual_artifacts: &[ArtifactReference],
    findings: &mut Vec<String>,
) {
    let expected_projection = serde_json::json!({
        "status": "registered",
        "outcome": "unknown",
        "quality_eligible": false,
        "failure_class": null,
        "failure_code": null,
        "retryable": null,
        "observed_model_provider": null,
        "observed_model_name": null,
        "observed_reasoning_effort": null,
        "observed_harness_name": null,
        "observed_harness_version": null,
        "observed_composition": null,
        "score": {
            "metric": null,
            "successes": null,
            "sample_size": null,
            "point": null,
            "lower": null,
            "upper": null,
            "confidence": null,
            "interval_method": null
        },
        "usage": {
            "input_tokens": null,
            "cache_tokens": null,
            "output_tokens": null,
            "cost_usd": null,
            "latency_ms": null
        },
        "decision": null,
        "started_at": null,
        "finished_at": null
    });
    let invalid = outcome != "unknown"
        || quality_eligible
        || envelope.status.as_deref() != Some("registered")
        || envelope.outcome.as_deref() != Some("unknown")
        || envelope.quality_eligible != Some(false)
        || envelope.terminal.is_some()
        || !envelope.artifacts.is_empty()
        || actual_projection != Some(&expected_projection)
        || !actual_artifacts.is_empty();
    if invalid {
        findings.push(format!(
            "attempt {attempt_id}: registered projection contains terminal or execution data"
        ));
    }
}

fn terminal_projection_matches(actual: &TerminalOutcome, expected: &TerminalOutcome) -> bool {
    actual.status() == expected.status()
        && actual.outcome() == expected.outcome()
        && actual.quality_eligible() == expected.quality_eligible()
        && actual.failure_class() == expected.failure_class()
        && actual.failure_code() == expected.failure_code()
        && actual.retryable() == expected.retryable()
        && actual.observed_model_provider == expected.observed_model_provider
        && actual.observed_model_name == expected.observed_model_name
        && actual.observed_reasoning_effort == expected.observed_reasoning_effort
        && actual.observed_harness_name == expected.observed_harness_name
        && actual.observed_harness_version == expected.observed_harness_version
        && actual.observed_composition == expected.observed_composition
        && actual.score() == expected.score()
        && actual.usage == expected.usage
        && actual.decision == expected.decision
        && actual.started_at == expected.started_at
        && actual.finished_at == expected.finished_at
}

fn artifact_projection_matches(actual: &ArtifactReference, expected: &ArtifactReference) -> bool {
    actual.kind == expected.kind
        && actual.sha256 == expected.sha256
        && actual.size_bytes == expected.size_bytes
        && media_types_compatible(&actual.media_type, &expected.media_type)
        && actual.cas_uri == expected.cas_uri
        && actual.source_name == expected.source_name
        && actual.required == expected.required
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
        let computed_digest = format!("sha256:{:x}", Sha256::digest(raw.as_bytes()));
        if computed_digest != stored_digest {
            findings.push(format!(
                "attempt {attempt_id}: record digest mismatch (computed {computed_digest})"
            ));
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

        let actual_projection: Option<Value> = match serde_json::from_str(&projection_json) {
            Ok(value) => Some(value),
            Err(error) => {
                findings.push(format!(
                    "attempt {attempt_id}: invalid stored projection: {error:#}"
                ));
                None
            }
        };
        if status != "registered" {
            if envelope.status.is_some()
                || envelope.outcome.is_some()
                || envelope.quality_eligible.is_some()
            {
                findings.push(format!(
                    "attempt {attempt_id}: terminal record contains a flat projection"
                ));
            }
            let actual_terminal = actual_projection.as_ref().and_then(|projection| {
                match serde_json::from_value::<TerminalOutcome>(projection.clone()) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        findings.push(format!(
                            "attempt {attempt_id}: invalid stored projection: {error:#}"
                        ));
                        None
                    }
                }
            });
            if let Some(expected_terminal) = envelope.terminal.as_ref() {
                if let Err(error) = validate_terminal(expected_terminal) {
                    findings.push(format!(
                        "attempt {attempt_id}: invalid terminal projection: {error:#}"
                    ));
                }
                if actual_terminal
                    .as_ref()
                    .is_some_and(|actual| !terminal_projection_matches(actual, expected_terminal))
                {
                    findings.push(format!(
                        "attempt {attempt_id}: terminal projection does not match record JSON"
                    ));
                }
            } else {
                findings.push(format!(
                    "attempt {attempt_id}: terminal projection missing for status {status}"
                ));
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
        let artifact_order = |left: &ArtifactReference, right: &ArtifactReference| {
            left.kind
                .cmp(&right.kind)
                .then_with(|| left.sha256.cmp(&right.sha256))
                .then_with(|| left.source_name.cmp(&right.source_name))
                .then_with(|| left.size_bytes.cmp(&right.size_bytes))
                .then_with(|| left.cas_uri.cmp(&right.cas_uri))
                .then_with(|| left.required.cmp(&right.required))
        };
        expected_artifacts.sort_by(artifact_order);
        actual_artifacts.sort_by(artifact_order);
        if actual_artifacts.len() != expected_artifacts.len()
            || actual_artifacts
                .iter()
                .zip(&expected_artifacts)
                .any(|(actual, expected)| !artifact_projection_matches(actual, expected))
        {
            findings.push(format!(
                "attempt {attempt_id}: linked artifact set does not match record JSON"
            ));
        }
        if status == "registered" {
            verify_registered_projection(
                &attempt_id,
                &outcome,
                quality_eligible,
                &envelope,
                actual_projection.as_ref(),
                &actual_artifacts,
                &mut findings,
            );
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

fn verify_with_cas(
    db_path: &Path,
    root: &Path,
    mut resolve: impl FnMut(&str, u64) -> Result<()>,
    scan: impl FnOnce() -> Result<BTreeSet<String>>,
) -> Result<VerifyReport> {
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening ledger {}", db_path.display()))?;
    let integrity = database_integrity(&conn)?;
    let hashes = referenced_hashes(&conn)?;
    let mut missing = Vec::new();
    let mut corrupt = Vec::new();
    for hash in &hashes {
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
        match resolve(hash, expected_size as u64) {
            Ok(()) => {}
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                }) =>
            {
                missing.push(hash.clone());
            }
            Err(error) => corrupt.push(format!("{hash}: {error}")),
        }
    }
    let found = scan()?;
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

/// Verify SQLite integrity and every referenced CAS object.
pub(crate) fn verify(db_path: &Path, artifact_root: Option<&Path>) -> Result<VerifyReport> {
    let root = artifact_root
        .map(PathBuf::from)
        .unwrap_or_else(|| artifacts_root(db_path));
    verify_with_cas(
        db_path,
        &root,
        |hash, size| resolve_object(&root, hash, size).map(drop),
        || scan_cas_objects_no_follow(&root),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn verify_open_cas(
    db_path: &Path,
    directory: &File,
    display_path: &Path,
) -> Result<VerifyReport> {
    verify_with_cas(
        db_path,
        display_path,
        |hash, size| resolve_open_object(directory, display_path, hash, size).map(drop),
        || scan_open_cas_objects_no_follow(directory, display_path).map(|(_, objects)| objects),
    )
}

#[cfg(test)]
mod tests;
