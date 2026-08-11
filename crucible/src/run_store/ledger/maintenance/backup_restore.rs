use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::artifacts::{cas_path, copy_cas_object, hash_file, verify_object};
use super::super::model::{canonical_digest, canonical_value, normalize_digest};
use super::super::{BACKUP_SCHEMA, CAS_TEMP_COUNTER};
use super::verification::{database_integrity, referenced_hashes, scan_cas_objects, verify};
use super::{BackupArtifact, BackupDatabase, BackupManifest, BackupReport, RestoreReport};

fn fsync_parent(path: &Path) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    OpenOptions::new()
        .read(true)
        .open(parent)
        .with_context(|| format!("opening parent directory {} for sync", parent.display()))?
        .sync_all()
        .with_context(|| format!("syncing parent directory {}", parent.display()))
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|v| v.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    if tmp.exists() {
        let _ = fs::remove_file(&tmp);
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)?;
    fsync_parent(path)?;
    Ok(())
}

fn backup_manifest_value(manifest: &BackupManifest) -> Result<Value> {
    let mut value = serde_json::to_value(manifest)?;
    value
        .as_object_mut()
        .expect("backup manifest serializes as object")
        .remove("manifest_digest");
    Ok(canonical_value(value))
}

fn backup_manifest_digest(manifest: &BackupManifest) -> Result<String> {
    canonical_digest(&backup_manifest_value(manifest)?, "backup manifest")
}

/// Allocate a unique backup staging path under the destination parent.
pub(crate) fn backup_stage_path(parent: &Path, out: &Path) -> PathBuf {
    let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{}.staging-{}-{nonce}",
        out.file_name().and_then(|v| v.to_str()).unwrap_or("backup"),
        std::process::id()
    ))
}

/// Create an immutable backup directory using SQLite's online backup API.
pub(crate) fn backup(db_path: &Path, artifacts_root: &Path, out: &Path) -> Result<BackupReport> {
    if out.exists() {
        bail!("backup target {} already exists", out.display())
    }
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = backup_stage_path(parent, out);
    let mut owns_stage = false;
    let result = (|| -> Result<BackupReport> {
        fs::create_dir(&stage)?;
        owns_stage = true;
        fs::create_dir(stage.join("artifacts"))?;
        let staged_db = stage.join("ledger.sqlite");
        let source = Connection::open(db_path)
            .with_context(|| format!("opening source ledger {}", db_path.display()))?;
        let mut destination =
            Connection::open(&staged_db).context("opening SQLite backup destination")?;
        let backup = rusqlite::backup::Backup::new(&source, &mut destination)
            .context("initializing SQLite online backup")?;
        backup
            .run_to_completion(100, Duration::from_millis(50), None)
            .context("running SQLite online backup")?;
        drop(backup);
        drop(destination);
        let staged_conn = Connection::open(&staged_db)?;
        if database_integrity(&staged_conn)? != "ok" {
            bail!("SQLite backup failed integrity check")
        }
        let hashes = referenced_hashes(&staged_conn)?;
        let mut artifacts = Vec::new();
        for hash in hashes {
            let (size, media_type, cas_uri): (i64, String, String) = staged_conn.query_row(
                "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
                params![hash],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let size = u64::try_from(size).context("backup artifact size is negative")?;
            let source = cas_path(artifacts_root, &hash)?;
            copy_cas_object(&source, &stage.join("artifacts"), Some(&hash), Some(size))?;
            artifacts.push(BackupArtifact {
                sha256: hash,
                size_bytes: size,
                media_type,
                cas_uri,
            });
        }
        artifacts.sort_by(|left, right| left.sha256.cmp(&right.sha256));
        let (db_sha256, db_size) = hash_file(&staged_db)?;
        let mut manifest = BackupManifest {
            schema_version: BACKUP_SCHEMA.to_string(),
            database: BackupDatabase {
                sha256: format!("sha256:{db_sha256}"),
                size_bytes: db_size,
            },
            artifacts,
            manifest_digest: String::new(),
        };
        manifest.manifest_digest = backup_manifest_digest(&manifest)?;
        let manifest_json = serde_json::to_vec_pretty(&manifest)?;
        write_file_atomic(&stage.join("manifest.json"), &manifest_json)?;
        let manifest_sha256 = format!("sha256:{:x}", Sha256::digest(&manifest_json));
        drop(staged_conn);
        drop(source);
        fs::rename(&stage, out).context("installing immutable backup directory")?;
        owns_stage = false;
        if let Err(error) = fsync_parent(out) {
            let _ = fs::remove_dir_all(out);
            let _ = fsync_parent(out);
            return Err(error);
        }
        Ok(BackupReport {
            schema_version: BACKUP_SCHEMA,
            backup: out.display().to_string(),
            database_sha256: manifest.database.sha256,
            artifacts: manifest.artifacts.len(),
            manifest_sha256,
        })
    })();
    if result.is_err() && owns_stage {
        let _ = fs::remove_dir_all(&stage);
        let _ = fsync_parent(&stage);
    }
    result
}

pub(crate) fn load_backup(backup: &Path) -> Result<(BackupManifest, PathBuf)> {
    let manifest_path = backup.join("manifest.json");
    let bytes =
        fs::read(&manifest_path).with_context(|| format!("reading {}", manifest_path.display()))?;
    let manifest: BackupManifest =
        serde_json::from_slice(&bytes).context("parsing backup manifest")?;
    if manifest.schema_version != BACKUP_SCHEMA {
        bail!("unsupported backup schema {:?}", manifest.schema_version)
    }
    if backup_manifest_digest(&manifest)? != manifest.manifest_digest {
        bail!("backup manifest digest mismatch")
    }
    Ok((manifest, backup.join("ledger.sqlite")))
}
fn manifest_artifact_hashes(manifest: &BackupManifest) -> Result<BTreeSet<String>> {
    manifest
        .artifacts
        .iter()
        .map(|artifact| normalize_digest(&artifact.sha256, "backup artifact sha256"))
        .collect()
}

fn validate_database_against_manifest(db_path: &Path, manifest: &BackupManifest) -> Result<()> {
    let (actual_hash, actual_size) = hash_file(db_path)?;
    let expected_hash = normalize_digest(&manifest.database.sha256, "backup database sha256")?;
    if actual_hash != expected_hash || actual_size != manifest.database.size_bytes {
        bail!("database bytes do not match backup manifest")
    }
    let conn = Connection::open(db_path)?;
    if database_integrity(&conn)? != "ok" {
        bail!("database failed integrity verification")
    }
    if referenced_hashes(&conn)? != manifest_artifact_hashes(manifest)? {
        bail!("database artifact references do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        let (size, media_type, cas_uri): (i64, String, String) = conn.query_row(
            "SELECT size_bytes, media_type, cas_uri FROM eval_artifacts WHERE sha256 = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if u64::try_from(size).unwrap_or(0) != artifact.size_bytes
            || media_type != artifact.media_type
            || cas_uri != artifact.cas_uri
        {
            bail!("database artifact metadata does not match backup manifest")
        }
    }
    Ok(())
}

fn validate_artifacts_against_manifest(
    artifacts_root: &Path,
    manifest: &BackupManifest,
) -> Result<()> {
    if fs::symlink_metadata(artifacts_root)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        bail!("restore artifact target must not be a symlink")
    }
    if !artifacts_root.is_dir() {
        bail!("restore artifact target is not a directory")
    }
    for entry in fs::read_dir(artifacts_root)? {
        let entry = entry?;
        if entry.file_name() != "sha256" {
            bail!("existing artifacts contain an unrelated target")
        }
    }
    if scan_cas_objects(artifacts_root)? != manifest_artifact_hashes(manifest)? {
        bail!("existing artifacts do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        verify_object(
            &cas_path(artifacts_root, &hash)?,
            &hash,
            artifact.size_bytes,
        )?;
    }
    Ok(())
}

fn restore_report(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    manifest: &BackupManifest,
) -> Result<RestoreReport> {
    let attempts =
        Connection::open(db_path)?.query_row("SELECT count(*) FROM eval_attempts", [], |row| {
            row.get::<_, i64>(0)
        })?;
    Ok(RestoreReport {
        schema_version: BACKUP_SCHEMA,
        backup: backup.display().to_string(),
        db: db_path.display().to_string(),
        artifacts_root: artifacts_root.display().to_string(),
        attempts: usize::try_from(attempts).context("restored attempt count exceeds usize")?,
        artifacts: manifest.artifacts.len(),
    })
}

/// Resolve one restore target without permitting lexical parent traversal.
fn normalized_target_path(path: &Path) -> Result<PathBuf> {
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        bail!(
            "restore target {} must not contain parent traversal",
            path.display()
        )
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let name = absolute
        .file_name()
        .with_context(|| format!("restore target {} has no file name", path.display()))?
        .to_os_string();
    let mut probe = absolute
        .parent()
        .with_context(|| format!("restore target {} has no parent", path.display()))?
        .to_path_buf();
    let mut missing = Vec::new();
    while !probe.exists() {
        let component = probe.file_name().with_context(|| {
            format!("restore target {} has no existing ancestor", path.display())
        })?;
        missing.push(component.to_os_string());
        if !probe.pop() {
            bail!("restore target {} has no existing ancestor", path.display())
        }
    }
    let mut normalized = fs::canonicalize(&probe)?;
    for component in missing.iter().rev() {
        normalized.push(component);
    }
    normalized.push(name);
    Ok(normalized)
}

fn install_staged_artifact_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() {
            bail!("staged restore artifacts must not contain symlinks")
        }
        if metadata.is_dir() {
            fs::create_dir(&target_path).with_context(|| {
                format!(
                    "creating restored artifact directory {}",
                    target_path.display()
                )
            })?;
            install_staged_artifact_tree(&source_path, &target_path)?;
        } else if metadata.is_file() {
            fs::hard_link(&source_path, &target_path).with_context(|| {
                format!("installing restored artifact {}", target_path.display())
            })?;
            fsync_parent(&target_path)?;
        } else {
            bail!(
                "staged restore artifact {} is not a regular file",
                source_path.display()
            )
        }
    }
    Ok(())
}

fn install_restore_targets_selected_inner<F: FnOnce()>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
    before_install: F,
) -> Result<()> {
    let db_stage = staged_db
        .parent()
        .context("staged restore database has no parent")?;
    let artifacts_stage = staged_artifacts
        .parent()
        .context("staged restore artifacts have no parent")?;
    let mut installed_artifacts = false;
    let mut installed_db = false;
    let result = (|| -> Result<()> {
        before_install();
        if install_artifacts {
            fs::create_dir(artifacts_root).context("creating restored artifact root")?;
            installed_artifacts = true;
            install_staged_artifact_tree(staged_artifacts, artifacts_root)?;
            fsync_parent(artifacts_root)?;
        }
        if install_db {
            fs::hard_link(staged_db, db_path).context("installing restored database")?;
            installed_db = true;
            fsync_parent(db_path)?;
        }
        fs::remove_dir_all(db_stage).context("removing database restore staging")?;
        if artifacts_stage != db_stage {
            fs::remove_dir_all(artifacts_stage).context("removing artifact restore staging")?;
        }
        fsync_parent(db_stage)?;
        if artifacts_stage != db_stage {
            fsync_parent(artifacts_stage)?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            if installed_db {
                let _ = fs::remove_file(db_path);
                let _ = fsync_parent(db_path);
            }
            if installed_artifacts {
                let _ = fs::remove_dir_all(artifacts_root);
                let _ = fsync_parent(artifacts_root);
            }
            let _ = fs::remove_dir_all(db_stage);
            let _ = fs::remove_dir_all(artifacts_stage);
            let _ = fsync_parent(db_stage);
            if artifacts_stage != db_stage {
                let _ = fsync_parent(artifacts_stage);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
pub(crate) fn install_restore_targets_selected(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
) -> Result<()> {
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        install_db,
        install_artifacts,
        || {},
    )
}

#[cfg(test)]
pub(crate) fn install_restore_targets_selected_with_hook<F: FnOnce()>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    install_db: bool,
    install_artifacts: bool,
    before_install: F,
) -> Result<()> {
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        install_db,
        install_artifacts,
        before_install,
    )
}
fn refuse_restore_stage_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "restore staging path {} must not be a symlink",
                path.display()
            )
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("inspecting restore staging path {}", path.display())),
    }
}

fn allocate_restore_stage_dirs<F: FnMut(&Path, &Path)>(
    db_parent: &Path,
    artifacts_parent: &Path,
    before_create: &mut F,
) -> Result<(PathBuf, PathBuf)> {
    loop {
        let (db_stage, artifacts_stage) = restore_stage_paths(db_parent, artifacts_parent);
        before_create(&db_stage, &artifacts_stage);
        match fs::create_dir(&db_stage) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                refuse_restore_stage_symlink(&db_stage)?;
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("creating database restore staging {}", db_stage.display())
                })
            }
        }
        match fs::create_dir(&artifacts_stage) {
            Ok(()) => return Ok((db_stage, artifacts_stage)),
            Err(error) => {
                fs::remove_dir(&db_stage).with_context(|| {
                    format!(
                        "removing unused database restore staging {}",
                        db_stage.display()
                    )
                })?;
                fsync_parent(&db_stage)?;
                if error.kind() == ErrorKind::AlreadyExists {
                    refuse_restore_stage_symlink(&artifacts_stage)?;
                    continue;
                }
                return Err(error).with_context(|| {
                    format!(
                        "creating artifact restore staging {}",
                        artifacts_stage.display()
                    )
                });
            }
        }
    }
}

pub(crate) fn restore_stage_paths(db_parent: &Path, artifacts_parent: &Path) -> (PathBuf, PathBuf) {
    let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    (
        db_parent.join(format!(
            ".restore-db-staging-{}-{nonce}",
            std::process::id()
        )),
        artifacts_parent.join(format!(
            ".restore-artifacts-staging-{}-{nonce}",
            std::process::id()
        )),
    )
}
fn restore_inner<S, C, I>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    mut before_stage_create: S,
    after_database_copy: C,
    before_install: I,
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
{
    let db_target = normalized_target_path(db_path)?;
    let artifacts_target = normalized_target_path(artifacts_root)?;
    if db_target == artifacts_target
        || db_target.starts_with(&artifacts_target)
        || artifacts_target.starts_with(&db_target)
    {
        bail!(
            "restore database and artifact targets overlap: {} and {}",
            db_path.display(),
            artifacts_root.display()
        )
    }
    let db_meta = fs::symlink_metadata(&db_target).ok();
    let artifacts_meta = fs::symlink_metadata(&artifacts_target).ok();
    if db_meta
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_symlink())
        || artifacts_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_symlink())
    {
        bail!("restore targets must not be symlinks")
    }
    let (manifest, backup_db) = load_backup(backup)?;
    validate_database_against_manifest(&backup_db, &manifest)?;
    validate_artifacts_against_manifest(&backup.join("artifacts"), &manifest)?;

    let db_exists = db_meta.is_some();
    let artifacts_exist = artifacts_meta.is_some();
    if db_exists {
        validate_database_against_manifest(&db_target, &manifest)
            .context("existing restore database does not match backup")?;
    }
    if artifacts_exist {
        validate_artifacts_against_manifest(&artifacts_target, &manifest)
            .context("existing restore artifacts do not match backup")?;
    }
    if db_exists && artifacts_exist {
        return restore_report(backup, &db_target, &artifacts_target, &manifest);
    }

    let parent = db_target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let artifact_parent = artifacts_target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(artifact_parent)?;
    let (db_stage, artifacts_stage) =
        allocate_restore_stage_dirs(parent, artifact_parent, &mut before_stage_create)?;
    let install_db = !db_exists;
    let install_artifacts = !artifacts_exist;
    let mut installation_completed = false;
    let result = (|| -> Result<RestoreReport> {
        let staged_artifacts = artifacts_stage.join("artifacts");
        fs::create_dir(&staged_artifacts)?;
        let staged_db = db_stage.join("ledger.sqlite");
        fs::copy(&backup_db, &staged_db)?;
        OpenOptions::new()
            .read(true)
            .open(&staged_db)
            .context("opening staged restore database for sync")?
            .sync_all()
            .context("syncing staged restore database")?;
        fsync_parent(&staged_db)?;
        after_database_copy(&staged_db);
        validate_database_against_manifest(&staged_db, &manifest)
            .context("staged restore database does not match backup manifest")?;
        for artifact in &manifest.artifacts {
            let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
            let source = cas_path(&backup.join("artifacts"), &hash)?;
            copy_cas_object(
                &source,
                &staged_artifacts,
                Some(&hash),
                Some(artifact.size_bytes),
            )?;
        }
        let staged_report = verify(&staged_db, Some(&staged_artifacts))?;
        if !staged_report.ok
            || !staged_report.missing_objects.is_empty()
            || !staged_report.corrupt_objects.is_empty()
        {
            bail!(
                "staged restore failed integrity verification: records={:?}, foreign_keys={:?}",
                staged_report.corrupt_records,
                staged_report.foreign_key_violations
            )
        }
        install_restore_targets_selected_inner(
            &staged_db,
            &staged_artifacts,
            &db_target,
            &artifacts_target,
            install_db,
            install_artifacts,
            before_install,
        )?;
        installation_completed = true;
        let final_report = verify(&db_target, Some(&artifacts_target))?;
        if !final_report.ok {
            bail!(
                "restored ledger failed final integrity verification: records={:?}, foreign_keys={:?}",
                final_report.corrupt_records,
                final_report.foreign_key_violations
            )
        }
        restore_report(backup, &db_target, &artifacts_target, &manifest)
    })();
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if installation_completed && install_db {
                let _ = fs::remove_file(&db_target);
                let _ = fsync_parent(&db_target);
            }
            if installation_completed && install_artifacts {
                let _ = fs::remove_dir_all(&artifacts_target);
                let _ = fsync_parent(&artifacts_target);
            }
            let _ = fs::remove_dir_all(&db_stage);
            let _ = fs::remove_dir_all(&artifacts_stage);
            let _ = fsync_parent(&db_stage);
            let _ = fsync_parent(&artifacts_stage);
            Err(error)
        }
    }
}

/// Restore a verified backup into absent targets, or complete a matching partial install.
pub(crate) fn restore(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
) -> Result<RestoreReport> {
    restore_inner(backup, db_path, artifacts_root, |_, _| {}, |_| {}, || {})
}

#[cfg(test)]
pub(crate) fn restore_with_hooks<S, C, I>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    before_stage_create: S,
    after_database_copy: C,
    before_install: I,
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
{
    restore_inner(
        backup,
        db_path,
        artifacts_root,
        before_stage_create,
        after_database_copy,
        before_install,
    )
}
