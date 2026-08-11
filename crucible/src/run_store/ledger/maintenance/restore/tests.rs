use super::*;
use crate::run_store::ledger::artifacts::{artifacts_root, cas_path, copy_cas_object};
use crate::run_store::ledger::attempts::{finalize_attempt, register_attempt};
use crate::run_store::ledger::maintenance::backup::backup;
use crate::run_store::ledger::maintenance::restore_validation::load_backup;
use crate::run_store::ledger::maintenance::verification::verify;
use crate::run_store::ledger::tests::{completed, registration, scratch};
#[cfg(target_os = "linux")]
use rusqlite::Connection;
use std::fs;

#[cfg(not(target_os = "linux"))]
#[test]
fn restore_refuses_unsupported_platform_before_mutation() {
    let root = scratch("restore-unsupported-platform");
    let db = root.join("ledger.sqlite");
    let artifacts = root.join("artifacts");

    let error = restore(&root.join("backup"), &db, &artifacts).unwrap_err();

    assert_eq!(
        error.to_string(),
        "ledger restore is supported only on Linux"
    );
    assert!(!db.exists());
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_refuses_checkout_database_before_target_mutation() {
    let db = Path::new("docs/restored.sqlite");
    let artifacts = Path::new("docs/restored-artifacts");
    assert!(!db.exists());
    assert!(!artifacts.exists());

    let error = restore(Path::new("docs/missing-restore-backup"), db, artifacts).unwrap_err();

    assert!(
        error.to_string().contains("runs/"),
        "error points callers at the allowed checkout target: {error}"
    );
    assert!(!db.exists());
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_overlapping_targets_before_staging() {
    let root = scratch("restore-overlap");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();

    let equal = root.join("equal");
    assert!(restore(&backup_dir, &equal, &equal).is_err());
    assert!(!equal.exists());
    let nested = root.join("nested");
    assert!(restore(&backup_dir, &nested.join("ledger.sqlite"), &nested).is_err());
    assert!(!nested.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_artifact_target_race_preserves_concurrent_winner() {
    let root = scratch("restore-artifact-target-race");
    let db_stage = root.join("db-stage");
    let artifacts_stage = root.join("artifacts-stage");
    let staged_db = db_stage.join("ledger.sqlite");
    let staged_artifacts = artifacts_stage.join("artifacts");
    let db_target = root.join("ledger.sqlite");
    let artifacts_target = root.join("artifacts");
    fs::create_dir_all(&db_stage).unwrap();
    fs::create_dir_all(&staged_artifacts).unwrap();
    fs::write(&staged_db, b"restored database").unwrap();
    let error = install_restore_targets_selected_with_hooks(
        &staged_db,
        &staged_artifacts,
        &db_target,
        &artifacts_target,
        (false, true),
        || {
            fs::create_dir(&artifacts_target).unwrap();
            fs::write(artifacts_target.join("winner"), b"concurrent winner").unwrap();
        },
        || {},
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("installing restored artifact tree"));
    assert_eq!(
        fs::read(artifacts_target.join("winner")).unwrap(),
        b"concurrent winner"
    );
    assert!(!db_target.exists());
    assert!(!db_stage.exists());
    assert!(!artifacts_stage.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rollback_preserves_concurrent_artifact_replacement() {
    let root = scratch("restore-rollback-replacement");
    let db_stage = root.join("db-stage");
    let artifacts_stage = root.join("artifacts-stage");
    let staged_db = db_stage.join("ledger.sqlite");
    let staged_artifacts = artifacts_stage.join("artifacts");
    let db_target = root.join("ledger.sqlite");
    let artifacts_target = root.join("artifacts");
    let displaced = root.join("restore-owned-artifacts");
    fs::create_dir_all(&db_stage).unwrap();
    fs::create_dir_all(&staged_artifacts).unwrap();
    fs::write(&staged_db, b"restored database").unwrap();
    fs::write(staged_artifacts.join("object"), b"restored artifact").unwrap();

    let error = install_restore_targets_selected_with_hooks(
        &staged_db,
        &staged_artifacts,
        &db_target,
        &artifacts_target,
        (true, true),
        || {},
        || {
            fs::rename(&artifacts_target, &displaced).unwrap();
            fs::create_dir(&artifacts_target).unwrap();
            fs::write(artifacts_target.join("winner"), b"concurrent replacement").unwrap();
            fs::create_dir(&db_target).unwrap();
        },
    )
    .unwrap_err();

    assert!(error.to_string().contains("installing restored database"));
    assert_eq!(
        fs::read(artifacts_target.join("winner")).unwrap(),
        b"concurrent replacement"
    );
    assert_eq!(
        fs::read(displaced.join("object")).unwrap(),
        b"restored artifact"
    );
}
#[cfg(target_os = "linux")]
fn restore_fixture(name: &str) -> (PathBuf, PathBuf, BackupManifest) {
    let root = scratch(name);
    let db = root.join("source.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();
    let (manifest, _) = load_backup(&backup_dir).unwrap();
    (root, backup_dir, manifest)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
enum SidecarEntry {
    File,
    Directory,
    Symlink,
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_sqlite_sidecar_entries_without_mutation() {
    for (suffix, kind) in [
        ("-journal", SidecarEntry::File),
        ("-wal", SidecarEntry::Directory),
        ("-shm", SidecarEntry::Symlink),
    ] {
        let (root, backup_dir, _) = restore_fixture(&format!(
            "restore-sidecar-{kind:?}-{}",
            suffix.trim_start_matches('-')
        ));
        let restored = root.join("restored");
        let db_target = restored.join("ledger.sqlite");
        let artifacts_target = restored.join("artifacts");
        fs::create_dir(&restored).unwrap();
        fs::write(&db_target, b"database target").unwrap();
        fs::create_dir(&artifacts_target).unwrap();
        fs::write(artifacts_target.join("owner"), b"artifact target").unwrap();

        let mut sidecar_name = db_target.file_name().unwrap().to_os_string();
        sidecar_name.push(suffix);
        let sidecar = restored.join(&sidecar_name);
        let sidecar_victim = root.join("sidecar-victim");
        match kind {
            SidecarEntry::File => fs::write(&sidecar, b"sidecar file").unwrap(),
            SidecarEntry::Directory => {
                fs::create_dir(&sidecar).unwrap();
                fs::write(sidecar.join("owner"), b"sidecar directory").unwrap();
            }
            SidecarEntry::Symlink => {
                fs::write(&sidecar_victim, b"sidecar victim").unwrap();
                std::os::unix::fs::symlink(&sidecar_victim, &sidecar).unwrap();
            }
        }
        let mut entries_before = fs::read_dir(&restored)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries_before.sort();

        let error = restore(&backup_dir, &db_target, &artifacts_target).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "restore destination SQLite sidecar {} already exists",
                sidecar.display()
            )
        );
        assert_eq!(fs::read(&db_target).unwrap(), b"database target");
        assert_eq!(
            fs::read(artifacts_target.join("owner")).unwrap(),
            b"artifact target"
        );
        match kind {
            SidecarEntry::File => {
                assert_eq!(fs::read(&sidecar).unwrap(), b"sidecar file");
            }
            SidecarEntry::Directory => {
                assert_eq!(
                    fs::read(sidecar.join("owner")).unwrap(),
                    b"sidecar directory"
                );
            }
            SidecarEntry::Symlink => {
                assert!(fs::symlink_metadata(&sidecar)
                    .unwrap()
                    .file_type()
                    .is_symlink());
                assert_eq!(fs::read_link(&sidecar).unwrap(), sidecar_victim);
                assert_eq!(fs::read(&sidecar_victim).unwrap(), b"sidecar victim");
            }
        }
        let mut entries_after = fs::read_dir(&restored)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries_after.sort();
        assert_eq!(entries_after, entries_before);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_parent_traversal_and_preserves_aliased_victim() {
    let (root, backup_dir, _) = restore_fixture("restore-parent-traversal-victim");
    let alias = root.join("alias");
    fs::create_dir(&alias).unwrap();
    let victim = root.join("victim.sqlite");
    fs::write(&victim, b"victim bytes").unwrap();
    let artifacts = root.join("traversal-target").join("artifacts");

    let error = restore(
        &backup_dir,
        &alias.join("..").join("victim.sqlite"),
        &artifacts,
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("parent traversal"));
    assert_eq!(fs::read(&victim).unwrap(), b"victim bytes");
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_symlinked_target_ancestry() {
    let (root, backup_dir, _) = restore_fixture("restore-symlink-ancestry");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&victim, &alias).unwrap();
    let artifacts = root.join("restored").join("artifacts");

    let error = restore(&backup_dir, &alias.join("ledger.sqlite"), &artifacts).unwrap_err();

    assert!(format!("{error:#}").contains("symlink or non-directory ancestry"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!victim.join("ledger.sqlite").exists());
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retries_owned_stage_directory_collision_without_removing_it() {
    let (root, backup_dir, _) = restore_fixture("restore-stage-collision-owned");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");
    let mut first = true;
    let mut collision = None;

    restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |db_stage, _| {
                if first {
                    fs::create_dir(db_stage).unwrap();
                    fs::write(db_stage.join("owner"), b"preexisting").unwrap();
                    collision = Some(db_stage.to_path_buf());
                    first = false;
                }
            },
            |_| {},
            || {},
            || {},
            || {},
        ),
    )
    .unwrap();

    assert_eq!(
        fs::read(collision.unwrap().join("owner")).unwrap(),
        b"preexisting"
    );
    assert!(db_target.is_file());
    assert!(artifacts_target.is_dir());
}
#[cfg(target_os = "linux")]
#[test]
fn restore_refuses_stage_symlink_and_preserves_its_victim() {
    let (root, backup_dir, _) = restore_fixture("restore-stage-symlink-victim");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let mut first = true;
    let mut created_db_stage = None;
    let mut collision = None;

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |db_stage, artifacts_stage| {
                if first {
                    std::os::unix::fs::symlink(&victim, artifacts_stage).unwrap();
                    created_db_stage = Some(db_stage.to_path_buf());
                    collision = Some(artifacts_stage.to_path_buf());
                    first = false;
                }
            },
            |_| {},
            || {},
            || {},
            || {},
        ),
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("restore staging path"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!created_db_stage.unwrap().exists());
    assert!(fs::symlink_metadata(collision.unwrap())
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!db_target.exists());
    assert!(!artifacts_target.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_staged_database_manifest_mismatch() {
    let (root, backup_dir, _) = restore_fixture("restore-staged-manifest-mismatch");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |_, _| {},
            |staged_db| fs::write(staged_db, b"corrupt staged database").unwrap(),
            || {},
            || {},
            || {},
        ),
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("staged restore database does not match"));
    assert!(!db_target.exists());
    assert!(!artifacts_target.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_install_race_preserves_concurrent_database_winner() {
    let (root, backup_dir, _) = restore_fixture("restore-outer-install-race");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |_, _| {},
            |_| {},
            || fs::write(&db_target, b"concurrent winner").unwrap(),
            || {},
            || {},
        ),
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("installing restored database"));
    assert_eq!(fs::read(&db_target).unwrap(), b"concurrent winner");
    assert!(artifacts_target.is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_journal_created_after_install_before_final_validation() {
    let (root, backup_dir, _) = restore_fixture("restore-final-sidecar-race");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");
    let expected_database = fs::read(backup_dir.join("ledger.sqlite")).unwrap();
    let mut journal_name = db_target.file_name().unwrap().to_os_string();
    journal_name.push("-journal");
    let journal = db_target.with_file_name(journal_name);
    let writer_target = db_target.clone();
    let writer_journal = journal.clone();

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |_, _| {},
            |_| {},
            || {},
            || {},
            move || {
                let connection = Connection::open(&writer_target).unwrap();
                connection
                    .pragma_update(None, "journal_mode", "PERSIST")
                    .unwrap();
                connection
                    .execute_batch(
                        "BEGIN IMMEDIATE;
                 UPDATE eval_attempts SET status = 'registered';
                 ROLLBACK;",
                    )
                    .unwrap();
                drop(connection);
                assert!(writer_journal.is_file());
            },
        ),
    )
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!(
            "restore destination SQLite sidecar {} already exists",
            journal.display()
        )
    );
    assert_eq!(fs::read(&db_target).unwrap(), expected_database);
    assert!(journal.is_file());
    assert!(artifacts_target.is_dir());
}
#[cfg(target_os = "linux")]
#[test]
fn restore_staging_roots_follow_their_destination_parents() {
    let root = scratch("restore-stage-parents");
    let db_parent = root.join("db-parent");
    let artifacts_parent = root.join("artifacts-parent");
    fs::create_dir_all(&db_parent).unwrap();
    fs::create_dir_all(&artifacts_parent).unwrap();
    let (db_stage, artifacts_stage) = super::restore_stage_paths(&db_parent, &artifacts_parent);
    assert_eq!(db_stage.parent(), Some(db_parent.as_path()));
    assert_eq!(artifacts_stage.parent(), Some(artifacts_parent.as_path()));
    assert_ne!(db_stage.parent(), artifacts_stage.parent());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_after_crash_between_atomic_artifacts_and_database_finishes() {
    let (root, backup_dir, _) = restore_fixture("restore-partial-crash-resume");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        restore_with_install_hook(
            &backup_dir,
            &db_target,
            &artifacts_target,
            (
                |_, _| {},
                |_| {},
                || {},
                || panic!("simulated restore crash"),
                || {},
            ),
        )
    }));
    assert!(interrupted.is_err());
    assert!(!db_target.exists());
    assert!(artifacts_target.is_dir());

    let report = restore(&backup_dir, &db_target, &artifacts_target).unwrap();
    assert_eq!(report.attempts, 1);
    assert!(verify(&db_target, Some(&artifacts_target)).unwrap().ok);
}

#[cfg(target_os = "linux")]
#[test]
fn restore_parent_replacement_never_redirects_installation() {
    let (root, backup_dir, _) = restore_fixture("restore-parent-replacement");
    let restored = root.join("restored");
    let displaced = root.join("displaced");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        (
            |_, _| {},
            |_| {},
            || {
                fs::rename(&restored, &displaced).unwrap();
                std::os::unix::fs::symlink(&victim, &restored).unwrap();
            },
            || {},
            || {},
        ),
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("symlink or non-directory ancestry"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!victim.join("ledger.sqlite").exists());
    assert!(!victim.join("artifacts").exists());
    assert!(displaced.join("ledger.sqlite").is_file());
    assert!(displaced.join("artifacts").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_target_parent_ancestry_syncs_each_created_entry() {
    let root = scratch("restore-parent-sync");
    let target = root
        .join("new-parent")
        .join("nested-parent")
        .join("ledger.sqlite");
    let mut synced = Vec::new();

    create_restore_target_parent_with_sync(&target, |parent| {
        synced.push(parent.to_path_buf());
        Ok(())
    })
    .unwrap();

    assert_eq!(synced, vec![root.clone(), root.join("new-parent")]);
    assert!(target.parent().unwrap().is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_installs_missing_database_after_partial_artifacts() {
    let (root, backup_dir, manifest) = restore_fixture("restore-partial-artifacts");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    let target_artifacts = restored.join("artifacts");
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "test artifact sha256").unwrap();
        let source = cas_path(&backup_dir.join("artifacts"), &hash).unwrap();
        copy_cas_object(
            &source,
            &target_artifacts,
            Some(&hash),
            Some(artifact.size_bytes),
        )
        .unwrap();
    }
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &target_artifacts,
    )
    .unwrap();
    assert_eq!(report.attempts, 1);
    assert!(restored.join("ledger.sqlite").is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_installs_missing_artifacts_after_partial_database() {
    let (root, backup_dir, _manifest) = restore_fixture("restore-partial-database");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    fs::copy(
        backup_dir.join("ledger.sqlite"),
        restored.join("ledger.sqlite"),
    )
    .unwrap();
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap();
    assert_eq!(report.artifacts, 1);
    assert!(restored.join("artifacts").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_rejects_unrelated_existing_database() {
    let (root, backup_dir, _manifest) = restore_fixture("restore-mismatch");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    fs::write(restored.join("ledger.sqlite"), b"unrelated target").unwrap();
    let error = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("does not match backup"));
    assert!(!restored.join("artifacts").exists());
}
