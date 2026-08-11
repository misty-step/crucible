use super::*;
use crate::run_store::ledger::artifacts::artifacts_root;
use crate::run_store::ledger::attempts::{
    claim_registered_attempt, finalize_attempt, register_and_claim_attempt, register_attempt,
    renew_attempt_execution,
};
use crate::run_store::ledger::maintenance::verify;
use crate::run_store::ledger::model::canonical_json;
use crate::run_store::ledger::query::show_attempt;
use crate::run_store::ledger::tests::{completed, registration, scratch};
use rusqlite::Connection;
use serde_json::Value;

#[test]
fn stale_unclaimed_registration_becomes_canonical_lost_record() {
    let root = scratch("canonical-stale-loss");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, 1).unwrap(), 1);
    let conn = Connection::open(&db).unwrap();
    let (
        status,
        outcome,
        quality_eligible,
        failure_class,
        failure_code,
        retryable,
        record_digest,
        raw,
    ): (String, String, i64, String, String, i64, String, String) = conn
        .query_row(
            "SELECT status, outcome, quality_eligible, failure_class,
                    failure_code, retryable, record_digest, record_json
             FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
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
        .unwrap();
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        (status, outcome, quality_eligible),
        ("lost".to_string(), "unknown".to_string(), 0)
    );
    assert_eq!(
        (failure_class, failure_code, retryable),
        ("infrastructure".to_string(), "stale_attempt".to_string(), 1)
    );
    for flat in [
        "status",
        "outcome",
        "quality_eligible",
        "failure_class",
        "failure_code",
        "retryable",
    ] {
        assert!(record.get(flat).is_none(), "{flat} must not be duplicated");
    }
    assert_eq!(record["terminal"]["status"], "lost");
    assert_eq!(record["terminal"]["outcome"], "unknown");
    assert_eq!(record["terminal"]["quality_eligible"], false);
    assert_eq!(record["terminal"]["failure_class"], "infrastructure");
    assert_eq!(record["terminal"]["failure_code"], "stale_attempt");
    assert_eq!(record["terminal"]["retryable"], true);
    assert_eq!(record["artifacts"], serde_json::json!([]));
    assert_eq!(
        canonical_json(&record, "lost attempt record").unwrap().1,
        record_digest
    );

    let (sequence, event_status, detail): (i64, String, String) = conn
        .query_row(
            "SELECT sequence, status, detail_json FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'lost'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(sequence, 1);
    assert_eq!(event_status, "lost");
    assert_eq!(
        detail["record_digest"].as_str(),
        Some(record_digest.as_str())
    );
    assert_eq!(detail["outcome"], "unknown");
    assert_eq!(detail["quality_eligible"], false);
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(report.ok, "{:?}", report.corrupt_records);
}

#[test]
fn renewed_execution_lease_excludes_live_attempt_from_stale_reconciliation() {
    let root = scratch("renewed-live-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let claimed = claim_registered_attempt(&db, &registration, 60_000).unwrap();
    assert!(claimed.execution_claimed);
    let initial_expiry: i64 = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT json_extract(detail_json, '$.lease_expires_at_unix_ms')
             FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'executing'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert!(renew_attempt_execution(&db, &registration, 120_000).unwrap());
    let conn = Connection::open(&db).unwrap();
    let renewed_expiry: i64 = conn
        .query_row(
            "SELECT json_extract(detail_json, '$.lease_expires_at_unix_ms')
             FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'executing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(renewed_expiry > initial_expiry);
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 0);
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    assert!(!finalized.reused);
    assert_eq!(finalized.status, "completed");
}

#[test]
fn expired_execution_lease_becomes_one_canonical_lost_transition() {
    let root = scratch("expired-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    let claimed = register_and_claim_attempt(&db, &registration).unwrap();
    assert!(claimed.execution_claimed);
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET detail_json = json_set(
             detail_json,
             '$.lease_expires_at_unix_ms',
             0
         )
         WHERE attempt_id = 'attempt-1' AND status = 'executing'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    assert!(!renew_attempt_execution(&db, &registration, 60_000).unwrap());
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 1);
    let detail = show_attempt(&db, "attempt-1").unwrap();
    assert_eq!(detail.attempt.status, "lost");
    assert_eq!(
        detail.attempt.failure_code.as_deref(),
        Some("stale_attempt")
    );
    let conn = Connection::open(&db).unwrap();
    let statuses = conn
        .prepare(
            "SELECT status FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        statuses,
        vec![
            "registered".to_string(),
            "executing".to_string(),
            "lost".to_string(),
        ]
    );
    drop(conn);

    let error = finalize_attempt(&db, &registration, &completed(&root), &root)
        .expect_err("expired claim already owns one canonical terminal transition");
    assert!(error
        .to_string()
        .contains("terminal retry conflicts with immutable content"));
}

#[test]
fn legacy_executing_event_without_deadline_expires_instead_of_wedging() {
    let root = scratch("legacy-expired-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_and_claim_attempt(&db, &registration).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET detail_json = json_remove(
                 detail_json,
                 '$.lease_expires_at_unix_ms'
             ),
             created_at_unix_ms = 0
         WHERE attempt_id = 'attempt-1' AND status = 'executing'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 1);
    assert_eq!(
        show_attempt(&db, "attempt-1").unwrap().attempt.status,
        "lost"
    );
}

#[test]
fn canonical_stale_transition_rolls_back_when_attempt_update_is_suppressed() {
    let root = scratch("reconcile-suppressed-update");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER suppress_stale_update BEFORE UPDATE OF record_digest ON eval_attempts
         WHEN OLD.attempt_id = 'attempt-1' AND OLD.status = 'registered'
         BEGIN
             SELECT RAISE(IGNORE);
         END;",
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    let error = reconcile_stale_attempts(&db, 1)
        .expect_err("suppressed canonical transition must fail atomically");
    assert!(
        error
            .to_string()
            .contains("terminal transition changed 0 rows"),
        "{error:#}"
    );
    let conn = Connection::open(&db).unwrap();
    let (status, event_count, lost_events): (String, i64, i64) = conn
        .query_row(
            "SELECT status,
                    (SELECT COUNT(*) FROM eval_attempt_events
                     WHERE attempt_id = 'attempt-1'),
                    (SELECT COUNT(*) FROM eval_attempt_events
                     WHERE attempt_id = 'attempt-1' AND status = 'lost')
             FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "registered");
    assert_eq!(event_count, 1);
    assert_eq!(lost_events, 0);
}
#[test]
fn stale_reconciliation_rejects_database_inside_checkout() {
    let db = std::env::current_dir()
        .unwrap()
        .join("unsafe-stale-reconciliation.sqlite");
    let error =
        reconcile_stale_attempts(&db, 1).expect_err("checkout database path must be rejected");
    assert!(error.to_string().contains("runs/"), "{error:#}");
    assert!(!db.exists());
}
