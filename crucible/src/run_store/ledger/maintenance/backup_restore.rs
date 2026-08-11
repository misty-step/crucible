#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::ffi::{CString, OsStr, OsString};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::fs::{self, OpenOptions};
#[cfg(target_os = "linux")]
use std::io::ErrorKind;
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use rusqlite::OpenFlags;
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::artifacts::{cas_path, copy_cas_object, hash_file};
#[cfg(target_os = "linux")]
use super::super::artifacts::{
    copy_cas_object_to_open_directory, resolve_object, resolve_open_object,
    scan_cas_objects_no_follow, scan_open_cas_objects_no_follow,
};
#[cfg(target_os = "linux")]
use super::super::model::normalize_digest;
use super::super::model::{canonical_digest, canonical_value};
#[cfg(target_os = "linux")]
use super::super::{file_identity, open_directory_at, FileIdentity};
use super::super::{BACKUP_SCHEMA, CAS_TEMP_COUNTER};
#[cfg(target_os = "linux")]
use super::verification::verify_open_cas;
use super::verification::{database_integrity, referenced_hashes};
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
    if !cfg!(unix) {
        bail!("ledger backup requires Unix descriptor-relative CAS support")
    }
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

#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
fn manifest_artifact_hashes(manifest: &BackupManifest) -> Result<BTreeSet<String>> {
    manifest
        .artifacts
        .iter()
        .map(|artifact| normalize_digest(&artifact.sha256, "backup artifact sha256"))
        .collect()
}

#[cfg(target_os = "linux")]
fn validate_database_against_manifest(db_path: &Path, manifest: &BackupManifest) -> Result<()> {
    let (actual_hash, actual_size) = hash_file(db_path)?;
    let expected_hash = normalize_digest(&manifest.database.sha256, "backup database sha256")?;
    if actual_hash != expected_hash || actual_size != manifest.database.size_bytes {
        bail!("database bytes do not match backup manifest")
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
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

#[cfg(target_os = "linux")]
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
    validate_artifact_contents_against_manifest(artifacts_root, manifest)
}

#[cfg(target_os = "linux")]
fn validate_open_artifacts_against_manifest(
    directory: &File,
    display_path: &Path,
    manifest: &BackupManifest,
) -> Result<()> {
    let (entries, found) = scan_open_cas_objects_no_follow(directory, display_path)?;
    if entries.iter().any(|entry| entry != "sha256") {
        bail!("existing artifacts contain an unrelated target")
    }
    if found != manifest_artifact_hashes(manifest)? {
        bail!("existing artifacts do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        resolve_open_object(directory, display_path, &hash, artifact.size_bytes)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_artifact_contents_against_manifest(
    artifacts_root: &Path,
    manifest: &BackupManifest,
) -> Result<()> {
    for entry in fs::read_dir(artifacts_root)? {
        let entry = entry?;
        if entry.file_name() != "sha256" {
            bail!("existing artifacts contain an unrelated target")
        }
    }
    if scan_cas_objects_no_follow(artifacts_root)? != manifest_artifact_hashes(manifest)? {
        bail!("existing artifacts do not match backup manifest")
    }
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        resolve_object(artifacts_root, &hash, artifact.size_bytes)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn restore_report(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    query_db_path: &Path,
    manifest: &BackupManifest,
) -> Result<RestoreReport> {
    let attempts = Connection::open_with_flags(query_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
        .query_row("SELECT count(*) FROM eval_attempts", [], |row| {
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

#[cfg(target_os = "linux")]
fn sqlite_fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "linux")]
fn c_string(value: &OsStr, field: &str) -> Result<CString> {
    CString::new(value.as_bytes()).with_context(|| format!("{field} contains NUL"))
}

#[cfg(target_os = "linux")]
fn open_directory(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options
        .open(path)
        .with_context(|| format!("opening restore directory {}", path.display()))
}

#[cfg(target_os = "linux")]
fn open_entry_at(parent: &File, name: &OsStr, directory: bool) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | if directory {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "linux")]
fn create_file_at(parent: &File, name: &OsStr) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "linux")]
fn absolute_target_path(path: &Path) -> Result<PathBuf> {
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
    let mut normalized = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => unreachable!("parent traversal rejected above"),
            Component::Prefix(_) => {
                bail!("restore target {} has an invalid prefix", path.display())
            }
        }
    }
    if normalized.file_name().is_none() {
        bail!("restore target {} has no file name", path.display())
    }
    Ok(normalized)
}

#[cfg(target_os = "linux")]
struct RestoreTarget {
    display_path: PathBuf,
    parent_path: PathBuf,
    parent: File,
}

#[cfg(target_os = "linux")]
impl RestoreTarget {
    fn name(&self) -> &OsStr {
        self.display_path
            .file_name()
            .expect("validated restore target has a file name")
    }
}

#[cfg(target_os = "linux")]
fn prepare_restore_target_with_sync<F>(
    path: &Path,
    create_parents: bool,
    sync: &mut F,
) -> Result<RestoreTarget>
where
    F: FnMut(&File, &Path) -> Result<()>,
{
    let display_path = absolute_target_path(path)?;
    let parent_path = display_path
        .parent()
        .context("restore target has no parent")?
        .to_path_buf();
    let mut directory = open_directory(Path::new("/"))?;
    let mut directory_path = PathBuf::from("/");
    for component in parent_path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let next = loop {
            match open_directory_at(&directory, name) {
                Ok(next) => break next,
                Err(error) if error.kind() == ErrorKind::NotFound && create_parents => {
                    let name = c_string(name, "restore target component")?;
                    if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o755) } == 0 {
                        sync(&directory, &directory_path)?;
                    } else {
                        let create_error = std::io::Error::last_os_error();
                        if create_error.kind() != ErrorKind::AlreadyExists {
                            return Err(create_error).with_context(|| {
                                format!(
                                    "creating restore target parent {}",
                                    directory_path.join(component.as_os_str()).display()
                                )
                            });
                        }
                    }
                }
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ELOOP) | Some(libc::ENOTDIR)
                    ) =>
                {
                    bail!(
                        "restore target {} contains symlink or non-directory ancestry at {}",
                        path.display(),
                        directory_path.join(component.as_os_str()).display()
                    )
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "opening restore target parent {}",
                            directory_path.join(component.as_os_str()).display()
                        )
                    })
                }
            }
        };
        directory = next;
        directory_path.push(name);
    }
    Ok(RestoreTarget {
        display_path,
        parent_path,
        parent: directory,
    })
}

#[cfg(target_os = "linux")]
fn sync_restore_directory(directory: &File, path: &Path) -> Result<()> {
    directory
        .sync_all()
        .with_context(|| format!("syncing restore directory {}", path.display()))
}

#[cfg(target_os = "linux")]
fn prepare_restore_target(path: &Path, create_parents: bool) -> Result<RestoreTarget> {
    prepare_restore_target_with_sync(path, create_parents, &mut sync_restore_directory)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn create_restore_target_parent_with_sync<F>(path: &Path, mut sync: F) -> Result<()>
where
    F: FnMut(&Path) -> Result<()>,
{
    prepare_restore_target_with_sync(path, true, &mut |_, parent| sync(parent)).map(|_| ())
}

#[cfg(target_os = "linux")]
fn open_restore_target(target: &RestoreTarget, directory: bool) -> Result<Option<File>> {
    let file = match open_entry_at(&target.parent, target.name(), directory) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "restore target {} must not be a symlink",
                target.display_path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("opening restore target {}", target.display_path.display())
            })
        }
    };
    let metadata = file.metadata()?;
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        bail!(
            "restore target {} has the wrong file type",
            target.display_path.display()
        )
    }
    Ok(Some(file))
}

#[cfg(target_os = "linux")]
fn target_entry_matches(target: &RestoreTarget, opened: &File) -> Result<bool> {
    let directory = opened.metadata()?.is_dir();
    match open_entry_at(&target.parent, target.name(), directory) {
        Ok(current) => {
            Ok(file_identity(&current.metadata()?) == file_identity(&opened.metadata()?))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Ok(false),
        Err(error) => Err(error).with_context(|| {
            format!(
                "checking restore target identity {}",
                target.display_path.display()
            )
        }),
    }
}

#[cfg(target_os = "linux")]
fn ensure_target_parent_current(target: &RestoreTarget) -> Result<()> {
    let current = prepare_restore_target(&target.display_path, false)?;
    if file_identity(&current.parent.metadata()?) != file_identity(&target.parent.metadata()?) {
        bail!(
            "restore target parent {} changed during restore",
            target.parent_path.display()
        )
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_existing_database(
    target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<Option<File>> {
    let Some(file) = open_restore_target(target, false)? else {
        return Ok(None);
    };
    validate_database_against_manifest(&sqlite_fd_path(&file), manifest)
        .context("existing restore database does not match backup")?;
    if !target_entry_matches(target, &file)? {
        bail!(
            "restore database target {} changed during validation",
            target.display_path.display()
        )
    }
    Ok(Some(file))
}

#[cfg(target_os = "linux")]
fn validate_existing_artifacts(
    target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<Option<File>> {
    let Some(directory) = open_restore_target(target, true)? else {
        return Ok(None);
    };
    validate_open_artifacts_against_manifest(&directory, &target.display_path, manifest)
        .context("existing restore artifacts do not match backup")?;
    if !target_entry_matches(target, &directory)? {
        bail!(
            "restore artifact target {} changed during validation",
            target.display_path.display()
        )
    }
    Ok(Some(directory))
}

#[cfg(target_os = "linux")]
fn validate_complete_targets(
    db_target: &RestoreTarget,
    artifacts_target: &RestoreTarget,
    manifest: &BackupManifest,
) -> Result<(File, File)> {
    let database = validate_existing_database(db_target, manifest)?
        .context("restored database target is missing")?;
    let artifacts = validate_existing_artifacts(artifacts_target, manifest)?
        .context("restored artifact target is missing")?;
    ensure_target_parent_current(db_target)?;
    ensure_target_parent_current(artifacts_target)?;
    Ok((database, artifacts))
}

#[cfg(target_os = "linux")]
fn rename_directory_noreplace(
    source_parent: &File,
    source_name: &OsStr,
    target: &RestoreTarget,
) -> Result<()> {
    let source = c_string(source_name, "restore artifact stage")?;
    let target_name = c_string(target.name(), "restore artifact target")?;
    if unsafe {
        libc::renameat2(
            source_parent.as_raw_fd(),
            source.as_ptr(),
            target.parent.as_raw_fd(),
            target_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).context("installing restored artifact tree");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn link_file_noreplace(
    source_parent: &File,
    source_name: &OsStr,
    target: &RestoreTarget,
) -> Result<()> {
    let source = c_string(source_name, "staged restore database")?;
    let target_name = c_string(target.name(), "restore database target")?;
    if unsafe {
        libc::linkat(
            source_parent.as_raw_fd(),
            source.as_ptr(),
            target.parent.as_raw_fd(),
            target_name.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).context("installing restored database");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
struct RestoreInstall<'a> {
    db_stage: &'a File,
    db_name: &'a OsStr,
    artifacts_stage: &'a File,
    artifacts_name: &'a OsStr,
    db_target: &'a RestoreTarget,
    artifacts_target: &'a RestoreTarget,
    selection: (bool, bool),
}

#[cfg(target_os = "linux")]
fn install_staged_restore<F, A>(
    install: RestoreInstall<'_>,
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    let (install_db, install_artifacts) = install.selection;
    before_install();
    if install_artifacts {
        rename_directory_noreplace(
            install.artifacts_stage,
            install.artifacts_name,
            install.artifacts_target,
        )?;
        sync_restore_directory(
            &install.artifacts_target.parent,
            &install.artifacts_target.parent_path,
        )?;
        after_artifacts_install();
    }
    if install_db {
        link_file_noreplace(install.db_stage, install.db_name, install.db_target)?;
        sync_restore_directory(&install.db_target.parent, &install.db_target.parent_path)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove_owned_entry(
    parent: &File,
    parent_path: &Path,
    name: &OsStr,
    identity: FileIdentity,
    directory: bool,
) {
    let Ok(entry) = open_entry_at(parent, name, directory) else {
        return;
    };
    let Ok(metadata) = entry.metadata() else {
        return;
    };
    if file_identity(&metadata) != identity {
        return;
    }
    drop(entry);
    let Ok(name) = c_string(name, "owned restore entry") else {
        return;
    };
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        let _ = sync_restore_directory(parent, parent_path);
    }
}

#[cfg(target_os = "linux")]
struct OwnedStage {
    path: PathBuf,
    parent_path: PathBuf,
    parent: File,
    name: OsString,
    directory: File,
    identity: FileIdentity,
}

#[cfg(all(test, target_os = "linux"))]
fn open_owned_stage(path: &Path) -> Result<OwnedStage> {
    let target = prepare_restore_target(path, false)?;
    let directory =
        open_restore_target(&target, true)?.context("restore staging directory is missing")?;
    let identity = file_identity(&directory.metadata()?);
    let name = target.name().to_os_string();
    Ok(OwnedStage {
        path: target.display_path,
        parent_path: target.parent_path,
        parent: target.parent,
        name,
        directory,
        identity,
    })
}

#[cfg(target_os = "linux")]
fn cleanup_restore_stages(
    db_stage: &OwnedStage,
    staged_db_name: &OsStr,
    staged_db_identity: FileIdentity,
    artifacts_stage: &OwnedStage,
    staged_artifacts_name: &OsStr,
    staged_artifacts_identity: FileIdentity,
) {
    remove_owned_entry(
        &db_stage.directory,
        &db_stage.path,
        staged_db_name,
        staged_db_identity,
        false,
    );
    remove_owned_entry(
        &artifacts_stage.directory,
        &artifacts_stage.path,
        staged_artifacts_name,
        staged_artifacts_identity,
        true,
    );
    remove_owned_entry(
        &db_stage.parent,
        &db_stage.parent_path,
        &db_stage.name,
        db_stage.identity,
        true,
    );
    if artifacts_stage.path != db_stage.path {
        remove_owned_entry(
            &artifacts_stage.parent,
            &artifacts_stage.parent_path,
            &artifacts_stage.name,
            artifacts_stage.identity,
            true,
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
fn install_restore_targets_selected_inner<F, A>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    selection: (bool, bool),
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    let db_stage_path = staged_db
        .parent()
        .context("staged restore database has no parent")?;
    let artifacts_stage_path = staged_artifacts
        .parent()
        .context("staged restore artifacts have no parent")?;
    let db_stage = open_owned_stage(db_stage_path)?;
    let artifacts_stage = open_owned_stage(artifacts_stage_path)?;
    let staged_db_target = prepare_restore_target(staged_db, false)?;
    let staged_artifacts_target = prepare_restore_target(staged_artifacts, false)?;
    let staged_db_file = open_restore_target(&staged_db_target, false)?
        .context("staged restore database is missing")?;
    let staged_artifacts_directory = open_restore_target(&staged_artifacts_target, true)?
        .context("staged restore artifacts are missing")?;
    let staged_db_identity = file_identity(&staged_db_file.metadata()?);
    let staged_artifacts_identity = file_identity(&staged_artifacts_directory.metadata()?);
    let db_target = prepare_restore_target(db_path, true)?;
    let artifacts_target = prepare_restore_target(artifacts_root, true)?;
    let result = install_staged_restore(
        RestoreInstall {
            db_stage: &db_stage.directory,
            db_name: staged_db_target.name(),
            artifacts_stage: &artifacts_stage.directory,
            artifacts_name: staged_artifacts_target.name(),
            db_target: &db_target,
            artifacts_target: &artifacts_target,
            selection,
        },
        before_install,
        after_artifacts_install,
    );
    cleanup_restore_stages(
        &db_stage,
        staged_db
            .file_name()
            .expect("staged database has a file name"),
        staged_db_identity,
        &artifacts_stage,
        staged_artifacts
            .file_name()
            .expect("staged artifacts have a file name"),
        staged_artifacts_identity,
    );
    result
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn install_restore_targets_selected_with_hooks<F, A>(
    staged_db: &Path,
    staged_artifacts: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    selection: (bool, bool),
    before_install: F,
    after_artifacts_install: A,
) -> Result<()>
where
    F: FnOnce(),
    A: FnOnce(),
{
    install_restore_targets_selected_inner(
        staged_db,
        staged_artifacts,
        db_path,
        artifacts_root,
        selection,
        before_install,
        after_artifacts_install,
    )
}

#[cfg(target_os = "linux")]
fn create_owned_stage(
    parent: &File,
    parent_path: &Path,
    path: &Path,
) -> Result<Option<OwnedStage>> {
    let name = path
        .file_name()
        .context("restore staging path has no file name")?;
    let name_c = c_string(name, "restore staging directory")?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o755) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == ErrorKind::AlreadyExists {
            match open_directory_at(parent, name) {
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ELOOP) | Some(libc::ENOTDIR)
                    ) =>
                {
                    bail!(
                        "restore staging path {} must not be a symlink or non-directory",
                        path.display()
                    )
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("opening restore staging {}", path.display()))
                }
            }
        }
        return Err(error).with_context(|| format!("creating restore staging {}", path.display()));
    }
    sync_restore_directory(parent, parent_path)?;
    let directory = open_directory_at(parent, name)
        .with_context(|| format!("opening restore staging {}", path.display()))?;
    let identity = file_identity(&directory.metadata()?);
    Ok(Some(OwnedStage {
        path: path.to_path_buf(),
        parent_path: parent_path.to_path_buf(),
        parent: parent.try_clone()?,
        name: name.to_os_string(),
        directory,
        identity,
    }))
}

#[cfg(target_os = "linux")]
fn allocate_restore_stage_dirs<F: FnMut(&Path, &Path)>(
    db_parent: &File,
    db_parent_path: &Path,
    artifacts_parent: &File,
    artifacts_parent_path: &Path,
    before_create: &mut F,
) -> Result<(OwnedStage, OwnedStage)> {
    loop {
        let (db_stage_path, artifacts_stage_path) =
            restore_stage_paths(db_parent_path, artifacts_parent_path);
        before_create(&db_stage_path, &artifacts_stage_path);
        let Some(db_stage) = create_owned_stage(db_parent, db_parent_path, &db_stage_path)? else {
            continue;
        };
        match create_owned_stage(
            artifacts_parent,
            artifacts_parent_path,
            &artifacts_stage_path,
        ) {
            Ok(Some(artifacts_stage)) => return Ok((db_stage, artifacts_stage)),
            Ok(None) => {
                remove_owned_entry(
                    &db_stage.parent,
                    &db_stage.parent_path,
                    &db_stage.name,
                    db_stage.identity,
                    true,
                );
            }
            Err(error) => {
                remove_owned_entry(
                    &db_stage.parent,
                    &db_stage.parent_path,
                    &db_stage.name,
                    db_stage.identity,
                    true,
                );
                return Err(error);
            }
        }
    }
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn restore_inner<S, C, I, A>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    mut before_stage_create: S,
    after_database_copy: C,
    before_install: I,
    after_artifacts_install: A,
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
    A: FnOnce(),
{
    let db_display = absolute_target_path(db_path)?;
    let artifacts_display = absolute_target_path(artifacts_root)?;
    if db_display == artifacts_display
        || db_display.starts_with(&artifacts_display)
        || artifacts_display.starts_with(&db_display)
    {
        bail!(
            "restore database and artifact targets overlap: {} and {}",
            db_path.display(),
            artifacts_root.display()
        )
    }
    let (manifest, backup_db) = load_backup(backup)?;
    validate_database_against_manifest(&backup_db, &manifest)?;
    validate_artifacts_against_manifest(&backup.join("artifacts"), &manifest)?;

    let db_target = prepare_restore_target(&db_display, true)?;
    let artifacts_target = prepare_restore_target(&artifacts_display, true)?;
    let existing_db = validate_existing_database(&db_target, &manifest)?;
    let existing_artifacts = validate_existing_artifacts(&artifacts_target, &manifest)?;
    if let (Some(database), Some(_)) = (&existing_db, &existing_artifacts) {
        ensure_target_parent_current(&db_target)?;
        ensure_target_parent_current(&artifacts_target)?;
        return restore_report(
            backup,
            &db_target.display_path,
            &artifacts_target.display_path,
            &sqlite_fd_path(database),
            &manifest,
        );
    }

    let (db_stage, artifacts_stage) = allocate_restore_stage_dirs(
        &db_target.parent,
        &db_target.parent_path,
        &artifacts_target.parent,
        &artifacts_target.parent_path,
        &mut before_stage_create,
    )?;
    let staged_artifacts_name = OsStr::new("artifacts");
    let staged_artifacts = artifacts_stage.path.join(staged_artifacts_name);
    let staged_artifacts_name_c = c_string(staged_artifacts_name, "staged restore artifact root")?;
    if unsafe {
        libc::mkdirat(
            artifacts_stage.directory.as_raw_fd(),
            staged_artifacts_name_c.as_ptr(),
            0o755,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("creating staged restore artifact root");
    }
    sync_restore_directory(&artifacts_stage.directory, &artifacts_stage.path)?;
    let staged_artifacts_directory =
        open_directory_at(&artifacts_stage.directory, staged_artifacts_name)
            .context("opening staged restore artifact root")?;
    let staged_artifacts_identity = file_identity(&staged_artifacts_directory.metadata()?);

    let staged_db_name = OsStr::new("ledger.sqlite");
    let staged_db = db_stage.path.join(staged_db_name);
    let mut input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&backup_db)
        .context("opening backup database for restore")?;
    let mut output = create_file_at(&db_stage.directory, staged_db_name)
        .context("creating staged restore database")?;
    std::io::copy(&mut input, &mut output)?;
    output.flush()?;
    output.sync_all()?;
    drop(output);
    sync_restore_directory(&db_stage.directory, &db_stage.path)?;
    after_database_copy(&staged_db);
    let staged_db_file = open_entry_at(&db_stage.directory, staged_db_name, false)
        .context("opening staged restore database")?;
    let staged_db_identity = file_identity(&staged_db_file.metadata()?);
    let staged_db_fd_path = sqlite_fd_path(&staged_db_file);
    validate_database_against_manifest(&staged_db_fd_path, &manifest)
        .context("staged restore database does not match backup manifest")?;
    for artifact in &manifest.artifacts {
        let hash = normalize_digest(&artifact.sha256, "backup artifact sha256")?;
        let source = cas_path(&backup.join("artifacts"), &hash)?;
        copy_cas_object_to_open_directory(
            &source,
            &staged_artifacts_directory,
            &staged_artifacts,
            Some(&hash),
            Some(artifact.size_bytes),
        )?;
    }
    let staged_report = verify_open_cas(
        &staged_db_fd_path,
        &staged_artifacts_directory,
        &staged_artifacts,
    )?;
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

    let install_result = install_staged_restore(
        RestoreInstall {
            db_stage: &db_stage.directory,
            db_name: staged_db_name,
            artifacts_stage: &artifacts_stage.directory,
            artifacts_name: staged_artifacts_name,
            db_target: &db_target,
            artifacts_target: &artifacts_target,
            selection: (existing_db.is_none(), existing_artifacts.is_none()),
        },
        before_install,
        after_artifacts_install,
    );
    cleanup_restore_stages(
        &db_stage,
        staged_db_name,
        staged_db_identity,
        &artifacts_stage,
        staged_artifacts_name,
        staged_artifacts_identity,
    );

    let complete = validate_complete_targets(&db_target, &artifacts_target, &manifest);
    let (database, artifacts) = match (install_result, complete) {
        (_, Ok(targets)) => targets,
        (Err(error), Err(_)) => return Err(error),
        (Ok(()), Err(error)) => return Err(error),
    };
    let final_report = verify_open_cas(
        &sqlite_fd_path(&database),
        &artifacts,
        &artifacts_target.display_path,
    )?;
    if !final_report.ok {
        bail!(
            "restored ledger failed final integrity verification: records={:?}, foreign_keys={:?}",
            final_report.corrupt_records,
            final_report.foreign_key_violations
        )
    }
    restore_report(
        backup,
        &db_target.display_path,
        &artifacts_target.display_path,
        &sqlite_fd_path(&database),
        &manifest,
    )
}

/// Restore a verified backup into absent targets, or complete a matching partial install.
#[cfg(target_os = "linux")]
pub(crate) fn restore(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
) -> Result<RestoreReport> {
    restore_inner(
        backup,
        db_path,
        artifacts_root,
        |_, _| {},
        |_| {},
        || {},
        || {},
    )
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn restore(
    _backup: &Path,
    _db_path: &Path,
    _artifacts_root: &Path,
) -> Result<RestoreReport> {
    bail!("ledger restore is supported only on Linux")
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn restore_with_install_hook<S, C, I, A>(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    before_stage_create: S,
    after_database_copy: C,
    before_install: I,
    after_artifacts_install: A,
) -> Result<RestoreReport>
where
    S: FnMut(&Path, &Path),
    C: FnOnce(&Path),
    I: FnOnce(),
    A: FnOnce(),
{
    restore_inner(
        backup,
        db_path,
        artifacts_root,
        before_stage_create,
        after_database_copy,
        before_install,
        after_artifacts_install,
    )
}
