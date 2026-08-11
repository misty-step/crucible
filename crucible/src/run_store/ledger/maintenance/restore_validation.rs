use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};

use super::super::artifacts::{
    hash_file, resolve_object, resolve_open_object, scan_cas_objects_no_follow,
    scan_open_cas_objects_no_follow,
};
use super::super::model::normalize_digest;
use super::super::BACKUP_SCHEMA;
use super::backup::backup_manifest_digest;
use super::verification::{database_integrity, referenced_hashes};
use super::{BackupManifest, RestoreReport};

// Restore validation implementation.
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
pub(super) fn manifest_artifact_hashes(manifest: &BackupManifest) -> Result<BTreeSet<String>> {
    manifest
        .artifacts
        .iter()
        .map(|artifact| normalize_digest(&artifact.sha256, "backup artifact sha256"))
        .collect()
}

#[cfg(target_os = "linux")]
fn hash_open_database(file: &File) -> Result<(String, u64)> {
    let mut reader = file;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(u64::try_from(read).context("database size exceeds u64")?)
            .context("database size overflows u64")?;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

#[cfg(target_os = "linux")]
fn validate_database_bytes(
    db_path: &Path,
    db_file: Option<&File>,
    manifest: &BackupManifest,
) -> Result<()> {
    let (actual_hash, actual_size) = match db_file {
        Some(file) => hash_open_database(file)?,
        None => hash_file(db_path)?,
    };
    let expected_hash = normalize_digest(&manifest.database.sha256, "backup database sha256")?;
    if actual_hash != expected_hash || actual_size != manifest.database.size_bytes {
        bail!("database bytes do not match backup manifest")
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_database_contents(conn: &Connection, manifest: &BackupManifest) -> Result<()> {
    if database_integrity(conn)? != "ok" {
        bail!("database failed integrity verification")
    }
    if referenced_hashes(conn)? != manifest_artifact_hashes(manifest)? {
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
pub(super) fn validate_database_against_manifest(
    db_path: &Path,
    db_file: Option<&File>,
    manifest: &BackupManifest,
) -> Result<()> {
    validate_database_bytes(db_path, db_file, manifest)?;
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    validate_database_contents(&conn, manifest)
}

#[cfg(target_os = "linux")]
pub(super) fn validate_open_database_against_manifest(
    db_path: &Path,
    db_file: &File,
    conn: &Connection,
    manifest: &BackupManifest,
) -> Result<()> {
    validate_database_bytes(db_path, Some(db_file), manifest)?;
    validate_database_contents(conn, manifest)
}

#[cfg(target_os = "linux")]
pub(super) fn validate_artifacts_against_manifest(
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
pub(super) fn validate_open_artifacts_against_manifest(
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
pub(super) fn validate_artifact_contents_against_manifest(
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
pub(super) fn restore_report(
    backup: &Path,
    db_path: &Path,
    artifacts_root: &Path,
    connection: &Connection,
    manifest: &BackupManifest,
) -> Result<RestoreReport> {
    let attempts = connection.query_row("SELECT count(*) FROM eval_attempts", [], |row| {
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
