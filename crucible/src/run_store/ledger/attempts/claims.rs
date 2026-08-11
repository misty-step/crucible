use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Transaction, TransactionBehavior};

use super::{existing_attempt, insert_registration_tx, next_event_sequence};
use crate::run_store::ledger::model::{AttemptRegistration, RegisteredAttempt};
use crate::run_store::{now_unix_ms, open_initialized, validate_db_write_path};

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
