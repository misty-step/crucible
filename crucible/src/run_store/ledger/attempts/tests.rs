use super::*;
use crate::run_store::ledger::artifacts::{cas_path, hash_file};
use crate::run_store::ledger::tests::{completed, registration, scratch};
use rusqlite::Connection;
use std::fs;
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

#[test]
fn duplicate_artifact_links_deduplicate_and_conflicts_fail() {
    let root = scratch("artifact-dedupe");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts.push(outcome.artifacts[0].clone());
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert_eq!(finalized.artifacts.len(), 1);

    let mut conflicting_registration = registration.clone();
    conflicting_registration.identity.attempt_id = "attempt-2".to_string();
    conflicting_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &conflicting_registration).unwrap();
    let mut conflicting = completed(&root);
    let mut conflicting_artifact = conflicting.artifacts[0].clone();
    conflicting_artifact.media_type = Some("application/json".to_string());
    conflicting.artifacts.push(conflicting_artifact);
    assert!(
        finalize_attempt(&db, &conflicting_registration, &conflicting, &root)
            .unwrap_err()
            .to_string()
            .contains("conflicting duplicate metadata")
    );
}

#[test]
fn duplicate_fallback_and_explicit_media_types_deduplicate_to_explicit() {
    let root = scratch("artifact-dedupe-fallback");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts[0].media_type = None;
    let mut explicit = outcome.artifacts[0].clone();
    explicit.media_type = Some("text/plain".to_string());
    outcome.artifacts.push(explicit);

    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert_eq!(finalized.artifacts.len(), 1);
    assert_eq!(finalized.artifacts[0].media_type, "text/plain");
}

fn reuse_artifact_with_media_types(
    tag: &str,
    first_media_type: Option<&str>,
    second_media_type: Option<&str>,
) -> Result<String> {
    let root = scratch(tag);
    let db = root.join("ledger.sqlite");
    let first_registration = registration(&root);
    register_attempt(&db, &first_registration)?;
    let mut first = completed(&root);
    first.artifacts[0].media_type = first_media_type.map(str::to_string);
    finalize_attempt(&db, &first_registration, &first, &root)?;

    let mut second_registration = registration(&root);
    second_registration.identity.attempt_id = "attempt-2".to_string();
    second_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &second_registration)?;
    let mut second = completed(&root);
    second.artifacts[0].media_type = second_media_type.map(str::to_string);
    finalize_attempt(&db, &second_registration, &second, &root)?;

    Ok(
        Connection::open(&db)?.query_row("SELECT media_type FROM eval_artifacts", [], |row| {
            row.get(0)
        })?,
    )
}

#[test]
fn explicit_media_type_promotes_existing_fallback() {
    assert_eq!(
        reuse_artifact_with_media_types("artifact-media-promote", None, Some("text/plain"))
            .unwrap(),
        "text/plain"
    );
}

#[test]
fn fallback_media_type_accepts_existing_explicit_type() {
    assert_eq!(
        reuse_artifact_with_media_types("artifact-media-fallback", Some("text/plain"), None)
            .unwrap(),
        "text/plain"
    );
}

#[test]
fn conflicting_explicit_media_types_remain_rejected() {
    let error = reuse_artifact_with_media_types(
        "artifact-media-conflict",
        Some("text/plain"),
        Some("application/json"),
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("conflicts with immutable metadata"));
}

#[cfg(unix)]
#[test]
fn concurrent_fresh_registrations_serialize_through_busy_timeout() {
    let root = scratch("registration-writer-serialization");
    let db = root.join("ledger.sqlite");
    let mut first_conn = open_initialized(&db).unwrap();
    let mut second_conn = open_initialized(&db).unwrap();
    let first = registration(&root);
    let mut second = first.clone();
    second.identity.attempt_id = "attempt-2".to_string();
    second.identity.idempotency_key = "key-2".to_string();
    let second_replay = second.clone();

    let first_tx = first_conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let first_registered =
        insert_registration_tx(&first_tx, &first, now_unix_ms().unwrap()).unwrap();

    let (started_sender, started_receiver) = mpsc::sync_channel(0);
    let (result_sender, result_receiver) = mpsc::channel();
    let registrar = thread::spawn(move || {
        started_sender.send(()).unwrap();
        result_sender
            .send(register_attempt_on_connection(&mut second_conn, &second))
            .unwrap();
    });
    started_receiver
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    match result_receiver.recv_timeout(Duration::from_secs(1)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Err(error) => panic!("registration result channel failed: {error}"),
        Ok(result) => panic!("registration bypassed the held writer: {result:?}"),
    }

    first_tx.commit().unwrap();
    let second_registered = result_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("registration did not resume within the busy timeout")
        .unwrap();
    registrar.join().unwrap();

    assert_eq!(first_registered.attempt_id, "attempt-1");
    assert_eq!(second_registered.attempt_id, "attempt-2");
    assert_eq!(
        register_attempt(&db, &first).unwrap().attempt_id,
        first_registered.attempt_id
    );
    assert_eq!(
        register_attempt(&db, &second_replay).unwrap().attempt_id,
        second_registered.attempt_id
    );
    let persisted: i64 = Connection::open(&db)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM eval_attempts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(persisted, 2);
}

#[cfg(unix)]
#[test]
fn finalization_publishes_cas_before_waiting_for_writer() {
    let root = scratch("cas-before-writer");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let (ready_sender, ready_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let writer_db = db.clone();
    let writer = thread::spawn(move || {
        let mut conn = Connection::open(writer_db).unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        ready_sender.send(()).unwrap();
        release_receiver.recv().unwrap();
        tx.commit().unwrap();
    });
    let writer_ready = ready_receiver.recv_timeout(Duration::from_secs(1)).is_ok();
    let artifact = outcome.artifacts[0].path.clone();
    let (digest, _) = hash_file(&root.join(&artifact)).unwrap();
    let canonical = cas_path(&artifacts_root(&db), &digest).unwrap();
    let finalize_db = db.clone();
    let finalize_root = root.clone();
    let finalizer = thread::spawn(move || {
        finalize_attempt(&finalize_db, &registration, &outcome, &finalize_root)
    });
    let published = (0..40).any(|_| {
        if canonical.exists() {
            true
        } else {
            thread::sleep(Duration::from_millis(25));
            false
        }
    });
    release_sender.send(()).unwrap();
    writer.join().unwrap();
    let finalized = finalizer.join().unwrap().unwrap();
    assert!(writer_ready, "held writer did not acquire its transaction");
    assert!(published, "CAS publication waited for the SQLite writer");
    assert!(!finalized.reused);
}

#[test]
fn zero_artifact_finalization_does_not_require_source_root() {
    let root = scratch("zero-artifacts");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts.clear();
    let source_root = root.join("deleted-source-root");
    let finalized = finalize_attempt(&db, &registration, &outcome, &source_root).unwrap();
    assert!(!finalized.reused);
    assert!(finalized.artifacts.is_empty());
}
#[cfg(unix)]
#[test]
fn blocked_artifact_staging_does_not_hold_writer_lock() {
    let root = scratch("staging-writer-lock");
    let db = root.join("ledger.sqlite");
    let first_registration = registration(&root);
    register_attempt(&db, &first_registration).unwrap();
    let outcome = completed(&root);

    let finalize_db = db.clone();
    let finalize_root = root.clone();
    let (finalize_sender, finalize_receiver) = mpsc::channel();
    let finalizer = thread::spawn(move || {
        finalize_sender
            .send(finalize_attempt(
                &finalize_db,
                &first_registration,
                &outcome,
                &finalize_root,
            ))
            .unwrap();
    });

    let mut concurrent = registration(&root);
    concurrent.identity.attempt_id = "attempt-2".to_string();
    concurrent.identity.idempotency_key = "key-2".to_string();
    let concurrent_db = db.clone();
    let (register_sender, register_receiver) = mpsc::channel();
    let registrar = thread::spawn(move || {
        register_sender
            .send(register_attempt(&concurrent_db, &concurrent))
            .unwrap();
    });

    let finalized = finalize_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("bounded artifact staging blocked finalization")
        .unwrap();
    let registered = register_receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("bounded artifact staging held the writer lock")
        .unwrap();
    finalizer.join().unwrap();
    registrar.join().unwrap();
    assert!(!finalized.reused);
    assert_eq!(registered.attempt_id, "attempt-2");
}

#[cfg(unix)]
#[test]
fn same_digest_rollback_republishes_private_stage_for_winner() {
    let root = scratch("same-digest-rollback");
    let db = root.join("ledger.sqlite");

    let first_registration = registration(&root);
    register_attempt(&db, &first_registration).unwrap();
    let mut second_registration = first_registration.clone();
    second_registration.identity.attempt_id = "attempt-2".to_string();
    second_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &second_registration).unwrap();

    let first_outcome = completed(&root);
    let second_outcome = first_outcome.clone();
    let (published_sender, published_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let first_db = db.clone();
    let first_root = root.clone();
    let first_thread = thread::spawn(move || {
        finalize_attempt_with(
            &first_db,
            &first_registration,
            &first_outcome,
            &first_root,
            move |_| {
                published_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                Err(anyhow::anyhow!("forced rollback"))
            },
        )
    });
    published_receiver
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    let second_db = db.clone();
    let second_root = root.clone();
    let second_thread = thread::spawn(move || {
        finalize_attempt(
            &second_db,
            &second_registration,
            &second_outcome,
            &second_root,
        )
    });
    thread::sleep(Duration::from_millis(100));
    release_sender.send(()).unwrap();

    let first_error = first_thread.join().unwrap().unwrap_err();
    assert!(first_error.to_string().contains("forced rollback"));
    let second = second_thread.join().unwrap().unwrap();
    verify_artifact_references(&artifacts_root(&db), &second.artifacts).unwrap();
}

#[test]
fn terminal_replay_uses_persisted_artifacts_after_source_deletion() {
    let root = scratch("terminal-replay");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let first = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    let second = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert!(second.reused);
    assert_eq!(second.record_digest, first.record_digest);
    assert_eq!(second.artifacts, first.artifacts);
    let mut conflict_score = outcome.score().clone();
    conflict_score.successes = Some(0);
    conflict_score.point = Some(0.0);
    conflict_score.lower = Some(0.0);
    let mut conflict = TerminalOutcome::completed_fail(conflict_score, true).unwrap();
    conflict.artifacts = outcome.artifacts.clone();
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
}

#[test]
fn terminal_replay_accepts_global_media_type_promotion() {
    let root = scratch("terminal-replay-media-promotion");
    let db = root.join("ledger.sqlite");
    let first_registration = registration(&root);
    register_attempt(&db, &first_registration).unwrap();
    let mut fallback = completed(&root);
    fallback.artifacts[0].media_type = None;
    let first = finalize_attempt(&db, &first_registration, &fallback, &root).unwrap();

    let mut second_registration = first_registration.clone();
    second_registration.identity.attempt_id = "attempt-2".to_string();
    second_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &second_registration).unwrap();
    finalize_attempt(&db, &second_registration, &completed(&root), &root).unwrap();
    let promoted: String = Connection::open(&db)
        .unwrap()
        .query_row("SELECT media_type FROM eval_artifacts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(promoted, "text/plain");

    fs::remove_file(root.join("evidence.txt")).unwrap();
    let replayed = finalize_attempt(&db, &first_registration, &fallback, &root).unwrap();
    assert!(replayed.reused);
    assert_eq!(replayed.record_digest, first.record_digest);
    let persisted: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT record_digest FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(persisted, first.record_digest);
}

#[test]
fn terminal_replay_rejects_deleted_cas_object() {
    let root = scratch("terminal-replay-missing-cas");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let cas_object = cas_path(&artifacts_root(&db), &finalized.artifacts[0].sha256).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    fs::remove_file(&cas_object).unwrap();
    let error = finalize_attempt(&db, &registration, &outcome, &root).unwrap_err();
    assert!(error.to_string().contains("verifying stored artifact"));
}

#[test]
fn terminal_replay_rejects_corrupt_cas_object() {
    let root = scratch("terminal-replay-corrupt-cas");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let cas_object = cas_path(&artifacts_root(&db), &finalized.artifacts[0].sha256).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    fs::write(&cas_object, b"corrupt terminal replay").unwrap();
    let error = finalize_attempt(&db, &registration, &outcome, &root).unwrap_err();
    assert!(error.to_string().contains("verifying stored artifact"));
    assert!(error.to_string().contains("corrupt"));
}

#[test]
fn conflicting_terminal_retry_is_rejected() {
    let root = scratch("conflict");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let first = completed(&root);
    finalize_attempt(&db, &registration, &first, &root).unwrap();
    let mut conflict_score = first.score().clone();
    conflict_score.successes = Some(0);
    conflict_score.point = Some(0.0);
    conflict_score.lower = Some(0.0);
    let mut conflict = TerminalOutcome::completed_fail(conflict_score, true).unwrap();
    conflict.artifacts = first.artifacts.clone();
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
}
