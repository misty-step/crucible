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
    let mut conflict = outcome;
    conflict.outcome = "fail".to_string();
    conflict.score.point = Some(0.0);
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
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
    let mut conflict = first;
    conflict.outcome = "fail".to_string();
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
}
