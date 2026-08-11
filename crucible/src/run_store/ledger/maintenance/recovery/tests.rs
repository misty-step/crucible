use std::fs;

use rusqlite::Connection;

use super::*;
use crate::run_store::ledger::artifacts::{artifacts_root, cas_path, copy_cas_object};
use crate::run_store::ledger::attempts::register_attempt;
use crate::run_store::ledger::query::query_artifact_references;
use crate::run_store::ledger::tests::{manifest_replay_fixture, registration, scratch};
use crate::run_store::ledger::verify;

#[test]
fn recovery_removes_only_crash_orphans_and_strict_verify_then_passes() {
    let (root, db, _, _, referenced_path) = manifest_replay_fixture("recover-orphans");
    let cas = artifacts_root(&db);
    let first_source = root.join("orphan-first");
    let second_source = root.join("orphan-second");
    fs::write(&first_source, b"published before interrupted commit one").unwrap();
    fs::write(&second_source, b"published before interrupted commit two").unwrap();
    let (first_digest, _) = copy_cas_object(&first_source, &cas, None, None).unwrap();
    let (second_digest, _) = copy_cas_object(&second_source, &cas, None, None).unwrap();
    let mut expected_removed = vec![first_digest.clone(), second_digest.clone()];
    expected_removed.sort();

    let before = verify(&db, Some(&cas)).unwrap();
    assert!(!before.ok);
    assert_eq!(before.orphan_objects, expected_removed);

    let report = recover_crash_orphans(&db, Some(&cas)).unwrap();
    let conn = Connection::open(&db).unwrap();
    let referenced = query_artifact_references(&conn, "replay-attempt").unwrap();
    assert_eq!(referenced.len(), 1);
    assert_eq!(report.removed_objects, expected_removed);
    assert_eq!(report.retained_objects, vec![referenced[0].sha256.clone()]);
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({
            "schema_version": "crucible.eval_ledger.v1",
            "db": db.display().to_string(),
            "artifacts_root": cas.display().to_string(),
            "removed_objects": report.removed_objects,
            "retained_objects": report.retained_objects,
        })
    );
    assert!(!cas_path(&cas, &first_digest).unwrap().exists());
    assert!(!cas_path(&cas, &second_digest).unwrap().exists());
    assert_eq!(fs::read(referenced_path).unwrap(), b"replay evidence");

    let after = verify(&db, Some(&cas)).unwrap();
    assert!(after.ok, "{after:?}");
    assert!(after.orphan_objects.is_empty());
}

#[test]
fn recovery_refuses_an_object_replacement_race() {
    let root = scratch("recover-race");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let cas = artifacts_root(&db);
    let source = root.join("orphan");
    let replacement = root.join("replacement");
    fs::write(&source, b"same crash orphan bytes").unwrap();
    fs::write(&replacement, b"same crash orphan bytes").unwrap();
    let (digest, _) = copy_cas_object(&source, &cas, None, None).unwrap();
    let object = cas_path(&cas, &digest).unwrap();
    let mut observed = false;

    let error = recover_crash_orphans_with(&db, &cas, |candidate| {
        assert_eq!(candidate, object);
        fs::remove_file(candidate)?;
        fs::rename(&replacement, candidate)?;
        observed = true;
        Ok(())
    })
    .unwrap_err();

    assert!(observed);
    assert!(error.to_string().contains("changed during recovery"));
    assert_eq!(fs::read(&object).unwrap(), b"same crash orphan bytes");
    assert!(!verify(&db, Some(&cas)).unwrap().ok);
}

#[test]
fn recovery_rejects_symlink_roots_and_objects_without_mutation() {
    use std::os::unix::fs::symlink;

    let root = scratch("recover-symlink");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let broad_root_error = recover_crash_orphans(&db, Some(std::path::Path::new("."))).unwrap_err();
    assert!(broad_root_error
        .to_string()
        .contains("must name a dedicated directory"));
    let real_cas = root.join("real-cas");
    fs::create_dir(&real_cas).unwrap();
    let alias = root.join("cas-alias");
    symlink(&real_cas, &alias).unwrap();

    let root_error = recover_crash_orphans(&db, Some(&alias)).unwrap_err();
    assert!(root_error
        .to_string()
        .contains("without following symlinks"));
    assert!(fs::read_dir(&real_cas).unwrap().next().is_none());

    let shard = real_cas.join("sha256").join("aa");
    fs::create_dir_all(&shard).unwrap();
    let outside = root.join("outside");
    fs::write(&outside, b"must remain").unwrap();
    let object = shard.join("a".repeat(62));
    symlink(&outside, &object).unwrap();

    let object_error = recover_crash_orphans(&db, Some(&real_cas)).unwrap_err();
    assert!(object_error
        .to_string()
        .contains("without following symlinks"));
    assert_eq!(fs::read(&outside).unwrap(), b"must remain");
    assert!(fs::symlink_metadata(object)
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn recovery_is_a_deterministic_no_op_when_the_cas_root_is_absent() {
    let root = scratch("recover-no-op");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let cas = artifacts_root(&db);
    assert!(!cas.exists());

    let first = recover_crash_orphans(&db, None).unwrap();
    let second = recover_crash_orphans(&db, None).unwrap();

    assert!(first.removed_objects.is_empty());
    assert!(first.retained_objects.is_empty());
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
    assert!(!cas.exists());
}
