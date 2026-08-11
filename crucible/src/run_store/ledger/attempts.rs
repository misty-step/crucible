use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;

use super::artifacts::{
    artifacts_root, cleanup_created_objects, ingest_artifacts, media_types_compatible,
    publish_staged_objects, remove_staged_objects, verify_artifact_references, CreatedCasObject,
};
use super::model::{
    bool_i64, canonical_json, definition_material, digest_uri, i64_from_u64, is_terminal_status,
    normalize_digest, treatment_material, validate_identity, validate_terminal, ArtifactReference,
    AttemptRegistration, FinalizedAttempt, NormalizedDefinition, RegisteredAttempt,
    RequestedTreatment, TerminalOutcome,
};
use super::query::query_artifact_references;
use crate::run_store::{now_unix_ms, open_initialized, validate_db_write_path};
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
    String,
    Option<String>,
);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportDisposition {
    Imported,
    Reused,
}
fn insert_envelope(record: &mut Value, name: &str, envelope: &Option<Value>) {
    if let (Value::Object(fields), Some(envelope)) = (record, envelope) {
        fields.insert(name.to_string(), envelope.clone());
    }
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
    let mut value = serde_json::json!({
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
    insert_envelope(
        &mut value,
        "request_envelope",
        &registration.request_envelope,
    );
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
            execution_claimed: false,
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
    let mut event_detail = serde_json::json!({
        "definition_digest": definition_digest,
        "treatment_digest": treatment_digest,
        "idempotency_key": registration.identity.idempotency_key,
    });
    insert_envelope(
        &mut event_detail,
        "request_envelope",
        &registration.request_envelope,
    );
    tx.execute(
        "INSERT INTO eval_attempt_events(
             attempt_id, sequence, status, detail_json, created_at_unix_ms
         ) VALUES (?1,0,'registered',?2,?3)",
        params![
            registration.identity.attempt_id,
            serde_json::to_string(&event_detail)?,
            now
        ],
    )?;
    Ok(RegisteredAttempt {
        attempt_id: registration.identity.attempt_id.clone(),
        idempotency_key: registration.identity.idempotency_key.clone(),
        definition_digest,
        treatment_digest,
        status: "registered".to_string(),
        execution_claimed: false,
    })
}

fn register_attempt_on_connection(
    conn: &mut rusqlite::Connection,
    registration: &AttemptRegistration,
) -> Result<RegisteredAttempt> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin attempt registration")?;
    let registered = insert_registration_tx(&tx, registration, now_unix_ms()?)?;
    tx.commit().context("commit attempt registration")?;
    Ok(registered)
}

/// Register and commit an attempt before any provider work starts.
pub(crate) fn register_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
) -> Result<RegisteredAttempt> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    register_attempt_on_connection(&mut conn, registration)
}

/// The generic Runner Exchange execution limit is seven days. Its canonical
/// claim therefore carries an eight-day deadline even when the producer does
/// not run a heartbeat.
const DEFAULT_EXECUTION_LEASE_MS: u64 = 8 * 24 * 60 * 60 * 1_000;

fn execution_lease_expiry(now: i64, lease_ms: u64) -> Result<i64> {
    if lease_ms == 0 {
        bail!("execution lease must be greater than zero")
    }
    let lease_ms = i64::try_from(lease_ms).context("execution lease exceeds i64")?;
    now.checked_add(lease_ms)
        .context("execution lease deadline overflow")
}

fn claim_execution_tx(
    tx: &Transaction<'_>,
    registration: &AttemptRegistration,
    registered: &mut RegisteredAttempt,
    now: i64,
    lease_ms: u64,
) -> Result<()> {
    if registered.status != "registered" {
        return Ok(());
    }
    let claimed: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM eval_attempt_events
             WHERE attempt_id = ?1 AND status = 'executing'
         )",
        params![registration.identity.attempt_id],
        |row| row.get(0),
    )?;
    if claimed {
        return Ok(());
    }
    let lease_expires_at_unix_ms = execution_lease_expiry(now, lease_ms)?;
    let sequence = next_event_sequence(tx, &registration.identity.attempt_id)?;
    tx.execute(
        "INSERT INTO eval_attempt_events(
             attempt_id, sequence, status, detail_json, created_at_unix_ms
         ) VALUES (?1,?2,'executing',?3,?4)",
        params![
            registration.identity.attempt_id,
            sequence,
            serde_json::to_string(&serde_json::json!({
                "idempotency_key": registration.identity.idempotency_key,
                "definition_digest": registered.definition_digest,
                "treatment_digest": registered.treatment_digest,
                "lease_expires_at_unix_ms": lease_expires_at_unix_ms,
            }))?,
            now,
        ],
    )?;
    tx.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = ?1 WHERE attempt_id = ?2",
        params![now, registration.identity.attempt_id],
    )?;
    registered.execution_claimed = true;
    Ok(())
}

/// Claim a committed registration immediately before its provider work starts.
pub(crate) fn claim_registered_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
    lease_ms: u64,
) -> Result<RegisteredAttempt> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin registered attempt execution claim")?;
    if existing_attempt(&tx, &registration.identity.attempt_id)?.is_none() {
        bail!(
            "attempt {} must be registered before execution is claimed",
            registration.identity.attempt_id
        )
    }
    let now = now_unix_ms()?;
    let mut registered = insert_registration_tx(&tx, registration, now)?;
    claim_execution_tx(&tx, registration, &mut registered, now, lease_ms)?;
    tx.commit()
        .context("commit registered attempt execution claim")?;
    Ok(registered)
}

/// Extend a live execution claim. An expired claim cannot be revived.
pub(crate) fn renew_attempt_execution(
    db_path: &Path,
    registration: &AttemptRegistration,
    lease_ms: u64,
) -> Result<bool> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin attempt execution lease renewal")?;
    if existing_attempt(&tx, &registration.identity.attempt_id)?.is_none() {
        bail!(
            "attempt {} must be registered before its execution lease is renewed",
            registration.identity.attempt_id
        )
    }
    let now = now_unix_ms()?;
    let registered = insert_registration_tx(&tx, registration, now)?;
    if registered.status != "registered" {
        tx.commit().context("commit terminal attempt lease no-op")?;
        return Ok(false);
    }
    let lease_expires_at_unix_ms = execution_lease_expiry(now, lease_ms)?;
    let changed = tx.execute(
        "UPDATE eval_attempt_events
         SET detail_json = json_set(
             detail_json,
             '$.lease_expires_at_unix_ms', ?2,
             '$.renewed_at_unix_ms', ?3
         )
         WHERE attempt_id = ?1 AND status = 'executing'
           AND COALESCE(
               CAST(json_extract(detail_json, '$.lease_expires_at_unix_ms') AS INTEGER),
               created_at_unix_ms
           ) > ?3",
        params![
            registration.identity.attempt_id,
            lease_expires_at_unix_ms,
            now
        ],
    )?;
    if changed == 1 {
        tx.execute(
            "UPDATE eval_attempts SET updated_at_unix_ms = ?1 WHERE attempt_id = ?2",
            params![now, registration.identity.attempt_id],
        )?;
    }
    tx.commit()
        .context("commit attempt execution lease renewal")?;
    Ok(changed == 1)
}

/// Register an attempt and atomically claim provider execution for its identity.
pub(crate) fn register_and_claim_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
) -> Result<RegisteredAttempt> {
    validate_db_write_path(db_path)?;
    let mut conn = open_initialized(db_path)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin attempt registration and execution claim")?;
    let now = now_unix_ms()?;
    let mut registered = insert_registration_tx(&tx, registration, now)?;
    claim_execution_tx(
        &tx,
        registration,
        &mut registered,
        now,
        DEFAULT_EXECUTION_LEASE_MS,
    )?;
    tx.commit()
        .context("commit attempt registration and execution claim")?;
    Ok(registered)
}

fn dedupe_artifact_references(references: &[ArtifactReference]) -> Result<Vec<ArtifactReference>> {
    let mut unique = BTreeMap::<(String, String), ArtifactReference>::new();
    for reference in references {
        let key = (reference.kind.clone(), reference.sha256.clone());
        if let Some(existing) = unique.get_mut(&key) {
            if existing.size_bytes != reference.size_bytes
                || !media_types_compatible(&existing.media_type, &reference.media_type)
                || existing.cas_uri != reference.cas_uri
            {
                bail!(
                    "artifact {} of kind {} has conflicting duplicate metadata",
                    reference.sha256,
                    reference.kind
                )
            }
            if existing.media_type == "application/octet-stream"
                && reference.media_type != "application/octet-stream"
            {
                existing.media_type.clone_from(&reference.media_type);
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
    let mut value = serde_json::json!({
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
    insert_envelope(
        &mut value,
        "request_envelope",
        &registration.request_envelope,
    );
    let (value, digest) = canonical_json(&value, "terminal record")?;
    Ok((value, digest))
}

fn terminal_record_matches(existing_raw: &str, candidate: &Value) -> bool {
    let Ok(mut existing) = serde_json::from_str::<Value>(existing_raw) else {
        return false;
    };
    let Some(existing_artifacts) = existing.get_mut("artifacts").and_then(Value::as_array_mut)
    else {
        return false;
    };
    let Some(candidate_artifacts) = candidate.get("artifacts").and_then(Value::as_array) else {
        return false;
    };
    if existing_artifacts.len() != candidate_artifacts.len() {
        return false;
    }
    for (existing, candidate) in existing_artifacts.iter_mut().zip(candidate_artifacts) {
        let (Some(existing), Some(candidate)) = (existing.as_object_mut(), candidate.as_object())
        else {
            return false;
        };
        let Some(candidate_media) = candidate.get("media_type") else {
            return false;
        };
        let compatible = match (
            existing.get("media_type").and_then(Value::as_str),
            candidate_media.as_str(),
        ) {
            (Some(existing), Some(candidate)) => media_types_compatible(existing, candidate),
            _ => false,
        };
        if !compatible {
            return false;
        }
        existing.insert("media_type".to_string(), candidate_media.clone());
    }
    &existing == candidate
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
            let fallback = "application/octet-stream";
            if existing_size != size
                || existing_uri != reference.cas_uri
                || !media_types_compatible(&existing_media, &reference.media_type)
            {
                bail!(
                    "artifact {} conflicts with immutable metadata",
                    reference.sha256
                )
            }
            if existing_media == fallback && reference.media_type != fallback {
                tx.execute(
                    "UPDATE eval_artifacts SET media_type = ?1
                     WHERE sha256 = ?2 AND media_type = ?3",
                    params![reference.media_type, reference.sha256, fallback],
                )?;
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

pub(super) fn next_event_sequence(tx: &Transaction<'_>, attempt_id: &str) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT COALESCE(MAX(sequence), -1) + 1 FROM eval_attempt_events WHERE attempt_id = ?1",
        params![attempt_id],
        |row| row.get(0),
    )?)
}

pub(super) fn terminal_update_tx(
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
            "SELECT idempotency_key, record_digest, record_json, status, outcome,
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
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    let Some((
        key,
        existing_digest,
        existing_record,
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
    if is_terminal_status(existing_status.as_str()) {
        if existing_digest == record_digest
            || terminal_record_matches(&existing_record, &record_value)
        {
            return Ok(FinalizedAttempt {
                attempt_id: registration.identity.attempt_id.clone(),
                record_digest: existing_digest,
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
    let score = outcome.score();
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
    let changed = tx.execute(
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
         WHERE attempt_id=?32 AND status='registered'",
        params![
            record_digest,
            outcome.status(),
            outcome.outcome(),
            bool_i64(outcome.quality_eligible()),
            outcome.failure_class(),
            outcome.failure_code(),
            outcome.retryable().map(bool_i64),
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
    if changed != 1 {
        bail!(
            "attempt {} terminal transition changed {changed} rows",
            registration.identity.attempt_id
        )
    }
    let mut event_detail = serde_json::json!({
        "record_digest": record_digest,
        "outcome": outcome.outcome(),
        "quality_eligible": outcome.quality_eligible(),
    });
    insert_envelope(
        &mut event_detail,
        "result_envelope",
        &outcome.result_envelope,
    );
    let sequence = next_event_sequence(tx, &registration.identity.attempt_id)?;
    tx.execute(
        "INSERT INTO eval_attempt_events(
             attempt_id, sequence, status, detail_json, created_at_unix_ms
         ) VALUES (?1,?2,?3,?4,?5)",
        params![
            registration.identity.attempt_id,
            sequence,
            outcome.status(),
            serde_json::to_string(&event_detail)?,
            now
        ],
    )?;
    Ok(FinalizedAttempt {
        attempt_id: registration.identity.attempt_id.clone(),
        record_digest,
        status: outcome.status().to_string(),
        outcome: outcome.outcome().to_string(),
        reused: false,
        artifacts: references.to_vec(),
        missing_artifacts: outcome.missing_artifacts.clone(),
    })
}
/// Finalize one registered attempt after all artifact bytes are in the CAS.
pub(crate) fn finalize_attempt(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
) -> Result<FinalizedAttempt> {
    finalize_attempt_with(db_path, registration, outcome, source_root, |_| Ok(()))
}

/// Storage-only hook for projecting compatibility rows before the terminal commit.
pub(in crate::run_store) fn finalize_attempt_with<F>(
    db_path: &Path,
    registration: &AttemptRegistration,
    outcome: &TerminalOutcome,
    source_root: &Path,
    mut after_terminal_update: F,
) -> Result<FinalizedAttempt>
where
    F: FnMut(&Transaction<'_>) -> Result<()>,
{
    validate_terminal(outcome)?;
    let read_conn =
        rusqlite::Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening registered attempt ledger {}", db_path.display()))?;
    read_conn
        .busy_timeout(std::time::Duration::from_secs(5))
        .context("setting registered attempt read timeout")?;
    let existing_status: Option<String> = read_conn
        .query_row(
            "SELECT status FROM eval_attempts WHERE attempt_id = ?1",
            params![registration.identity.attempt_id],
            |row| row.get(0),
        )
        .optional()?;
    if existing_status.as_deref().is_some_and(is_terminal_status) {
        let references = query_artifact_references(&read_conn, &registration.identity.attempt_id)?;
        verify_artifact_references(&artifacts_root(db_path), &references)?;
        drop(read_conn);
        let mut conn = open_initialized(db_path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin terminal attempt transaction")?;
        let result = terminal_update_tx(&tx, registration, outcome, &references, now_unix_ms()?)?;
        after_terminal_update(&tx)?;
        tx.commit().context("commit terminal replay")?;
        return Ok(result);
    }
    drop(read_conn);

    let mut created = Vec::<CreatedCasObject>::new();
    let result = (|| -> Result<FinalizedAttempt> {
        let (references, mut missing) = ingest_artifacts(
            source_root,
            &artifacts_root(db_path),
            &outcome.artifacts,
            &mut created,
        )?;
        let mut outcome = outcome.clone();
        outcome.missing_artifacts.append(&mut missing);
        publish_staged_objects(&mut created)?;
        let mut conn = open_initialized(db_path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("begin terminal attempt transaction")?;
        let result = terminal_update_tx(&tx, registration, &outcome, &references, now_unix_ms()?)?;
        after_terminal_update(&tx)?;
        tx.commit().context("commit terminal attempt")?;
        remove_staged_objects(&created)?;
        Ok(result)
    })();
    match result {
        Ok(result) => Ok(result),
        Err(error) => {
            if let Err(cleanup_error) = cleanup_created_objects(db_path, &created) {
                return Err(error.context(format!("CAS cleanup failed: {cleanup_error:#}")));
            }
            Err(error)
        }
    }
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

#[cfg(test)]
mod tests;
