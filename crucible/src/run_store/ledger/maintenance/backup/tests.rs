use super::*;
use crate::run_store::ledger::artifacts::artifacts_root;
use crate::run_store::ledger::attempts::{finalize_attempt, register_attempt};
use crate::run_store::ledger::maintenance::{restore, verify};
use crate::run_store::ledger::query::show_attempt;
use crate::run_store::ledger::tests::{completed, registration, scratch};

#[test]
fn malformed_sqlite_cas_digest_is_reported_without_path_panic() {
    let root = scratch("malformed-cas");
    let db = root.join("ledger.sqlite");
    let cas = root.join("cas");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO eval_artifacts(sha256, size_bytes, media_type, cas_uri, created_at_unix_ms)
             VALUES ('not-a-digest', 0, 'text/plain', 'cas://sha256/not-a-digest', 0)",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_objects
        .iter()
        .any(|entry| entry.contains("not-a-digest")));
    let out = root.join("backup");
    assert!(backup(&db, &cas, &out).is_err());
    assert!(!out.exists());
    assert!(!fs::read_dir(&root).unwrap().flatten().any(|entry| entry
        .file_name()
        .to_string_lossy()
        .starts_with(".backup.staging-")));
}
#[test]
fn backup_stage_paths_are_unique_for_same_destination() {
    let root = scratch("backup-stage-unique");
    let out = root.join("backup");
    let first = backup_stage_path(&root, &out);
    let second = backup_stage_path(&root, &out);
    assert_ne!(first, second);
    assert_eq!(first.parent(), Some(root.as_path()));
    assert_eq!(second.parent(), Some(root.as_path()));
}
#[cfg(target_os = "linux")]
#[test]
fn online_backup_and_clean_restore_preserve_attempts() {
    let root = scratch("backup-restore");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    assert!(verify(&db, Some(&cas)).unwrap().ok);
    let mut writer = Connection::open(&db).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    let pending = writer.transaction().unwrap();
    pending
            .execute(
                "UPDATE eval_attempts SET updated_at_unix_ms = updated_at_unix_ms + 1 WHERE attempt_id = ?1",
                params!["attempt-1"],
            )
            .unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();
    pending.commit().unwrap();
    let restored = root.join("restored");
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap();
    assert_eq!(report.attempts, 1);
    assert!(
        verify(
            &restored.join("ledger.sqlite"),
            Some(&restored.join("artifacts")),
        )
        .unwrap()
        .ok
    );
    assert_eq!(
        show_attempt(&restored.join("ledger.sqlite"), "attempt-1")
            .unwrap()
            .artifacts
            .len(),
        1
    );
}
