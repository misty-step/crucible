use super::*;
use crate::run_store::ledger::attempts::{finalize_attempt, register_attempt};
use crate::run_store::ledger::query::{resolve_artifact_uri, show_attempt};
use crate::run_store::ledger::tests::{completed, completed_with_score, registration, scratch};
use std::fs;

#[test]
fn cas_uri_lookup_and_corruption_are_visible_to_verify() {
    let root = scratch("cas-verify");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let uri = finalized.artifacts[0].cas_uri.clone();
    let resolved = resolve_artifact_uri(&db, &cas, &uri).unwrap();
    assert!(resolved.exists());
    fs::write(&resolved, b"corrupted").unwrap();
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert_eq!(report.corrupt_objects.len(), 1);
}

#[cfg(unix)]
#[test]
fn referenced_cas_symlink_is_rejected_by_resolution_and_verification() {
    let root = scratch("cas-referenced-symlink");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let uri = finalized.artifacts[0].cas_uri.clone();
    let object = resolve_artifact_uri(&db, &cas, &uri).unwrap();
    let replacement = root.join("replacement");
    fs::write(&replacement, b"durable evidence").unwrap();
    fs::remove_file(&object).unwrap();
    std::os::unix::fs::symlink(&replacement, &object).unwrap();

    assert!(resolve_artifact_uri(&db, &cas, &uri).is_err());
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert_eq!(report.corrupt_objects.len(), 1);
}

#[test]
fn verify_hashes_the_persisted_record_bytes_with_floating_point_scores() {
    let root = scratch("verify-floating-record");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed_with_score(
        &root,
        crate::run_store::ledger::ScoreFields {
            metric: Some("pass_rate".to_string()),
            successes: Some(1),
            sample_size: Some(2),
            point: Some(0.5),
            lower: Some(0.09452865480086614),
            upper: Some(0.9054713451991339),
            confidence: Some(0.95),
            interval_method: Some("wilson".to_string()),
        },
    );
    finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(report.ok, "{:?}", report.corrupt_records);
}

#[test]
fn verify_accepts_historical_fallback_after_media_type_promotion() {
    let root = scratch("verify-media-promotion");
    let db = root.join("ledger.sqlite");
    let first_registration = registration(&root);
    register_attempt(&db, &first_registration).unwrap();
    let mut fallback = completed(&root);
    fallback.artifacts[0].media_type = None;
    finalize_attempt(&db, &first_registration, &fallback, &root).unwrap();

    let mut second_registration = first_registration;
    second_registration.identity.attempt_id = "attempt-2".to_string();
    second_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &second_registration).unwrap();
    finalize_attempt(&db, &second_registration, &completed(&root), &root).unwrap();

    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(report.ok, "{:?}", report.corrupt_records);
}

#[test]
fn verify_rejects_definition_digest_tampering() {
    let root = scratch("verify-definition-tamper");
    let db = root.join("ledger.sqlite");
    let registered = register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_definitions SET definition_json = ?1 WHERE definition_digest = ?2",
        params![
            serde_json::json!({"tampered":true}).to_string(),
            registered.definition_digest
        ],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("definition") && finding.contains("mismatch")));
}

#[test]
fn verify_rejects_treatment_digest_tampering() {
    let root = scratch("verify-treatment-tamper");
    let db = root.join("ledger.sqlite");
    let registered = register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_treatments SET requested_json = ?1 WHERE treatment_digest = ?2",
        params![
            serde_json::json!({"tampered":true}).to_string(),
            registered.treatment_digest
        ],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("treatment") && finding.contains("mismatch")));
}

#[test]
fn verify_rejects_record_json_digest_tampering() {
    let root = scratch("verify-record-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET record_json = ?1 WHERE attempt_id = 'attempt-1'",
        params![serde_json::json!({"tampered":true}).to_string()],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("attempt attempt-1") && finding.contains("record digest")));
}

#[test]
fn verify_rejects_recomputed_contradictory_record_envelope() {
    let root = scratch("verify-envelope-identity-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: Value = serde_json::from_str(&raw).unwrap();
    record["source"] = Value::String("tampered-source".to_string());
    let (record, digest) =
        crate::run_store::ledger::model::canonical_json(&record, "test record").unwrap();
    conn.execute(
        "UPDATE eval_attempts SET record_json = ?1, record_digest = ?2
         WHERE attempt_id = 'attempt-1'",
        params![serde_json::to_string(&record).unwrap(), digest],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("envelope source")));
}

#[test]
fn verify_rejects_deleted_registration_event() {
    let root = scratch("verify-event-delete");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM eval_attempt_events WHERE attempt_id = 'attempt-1' AND sequence = 0",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(
        report
            .corrupt_records
            .iter()
            .any(|finding| finding.contains("first lifecycle event")
                || finding.contains("contiguous"))
    );
}

#[test]
fn verify_rejects_reordered_lifecycle_events() {
    let root = scratch("verify-event-reorder");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET sequence = sequence + 2 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET sequence = CASE sequence WHEN 2 THEN 1 WHEN 3 THEN 0 ELSE sequence END
         WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("first lifecycle event")
            || finding.contains("after a terminal")));
}

#[test]
fn verify_rejects_contradictory_terminal_event_detail() {
    let root = scratch("verify-event-contradiction");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET detail_json = ?1
         WHERE attempt_id = 'attempt-1' AND status = 'completed'",
        params![serde_json::json!({
            "record_digest": finalized.record_digest,
            "outcome": "fail",
            "quality_eligible": true,
        })
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("terminal event") && finding.contains("does not match")));
}

#[test]
fn verify_and_show_reject_malformed_event_detail() {
    let root = scratch("verify-event-malformed");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET detail_json = '{' WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);
    let show_error = show_attempt(&db, "attempt-1").unwrap_err();
    assert!(format!("{show_error:#}").contains("event detail"));
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("invalid detail JSON")));
}

#[test]
fn verify_rejects_negative_size_for_empty_cas_object() {
    let root = scratch("verify-negative-empty-artifact");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    fs::write(root.join("evidence.txt"), b"").unwrap();
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_artifacts SET size_bytes = -1 WHERE sha256 = ?1",
        params![finalized.artifacts[0].sha256],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_objects
        .iter()
        .any(|finding| finding.contains("artifact size is negative")));
}

#[test]
fn verify_rejects_recomputed_registered_projection_tampering() {
    let root = scratch("verify-registered-projection-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: Value = serde_json::from_str(&raw).unwrap();
    record["failure_class"] = Value::String("infrastructure".to_string());
    let (record, digest) =
        crate::run_store::ledger::model::canonical_json(&record, "test record").unwrap();
    conn.execute(
        "UPDATE eval_attempts
         SET failure_class = 'infrastructure', record_json = ?1, record_digest = ?2
         WHERE attempt_id = 'attempt-1'",
        params![serde_json::to_string(&record).unwrap(), digest],
    )
    .unwrap();
    drop(conn);

    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("invalid record envelope")));
}

#[test]
fn verify_rejects_attempt_projection_tampering() {
    let root = scratch("verify-projection-tamper");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET status = 'failed' WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report.corrupt_records.iter().any(|finding| {
        finding.contains("invalid stored projection")
            || finding.contains("terminal projection does not match record JSON")
    }));
}

#[test]
fn verify_rejects_linked_artifact_set_tampering() {
    let root = scratch("verify-artifact-link-tamper");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM eval_attempt_artifacts WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("linked artifact set")));
}

#[test]
fn verify_rejects_foreign_key_violation_inserted_with_checks_off() {
    let root = scratch("verify-foreign-key");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO eval_attempt_artifacts(attempt_id, kind, sha256, source_name, required)
         VALUES ('missing-attempt', 'broken', '0000000000000000000000000000000000000000000000000000000000000000', NULL, 1)",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(!report.foreign_key_violations.is_empty());
}
