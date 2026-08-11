use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::artifacts::{cas_path, copy_cas_object, hash_file};
use super::super::filesystem::sync_parent_directory;
use super::super::model::{canonical_digest, canonical_value};
use super::super::{BACKUP_SCHEMA, CAS_TEMP_COUNTER};
use super::verification::{database_integrity, referenced_hashes};
use super::{BackupArtifact, BackupDatabase, BackupManifest, BackupReport};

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
    sync_parent_directory(path)?;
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

pub(super) fn backup_manifest_digest(manifest: &BackupManifest) -> Result<String> {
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
        if let Err(error) = sync_parent_directory(out) {
            let _ = fs::remove_dir_all(out);
            let _ = sync_parent_directory(out);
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
        let _ = sync_parent_directory(&stage);
    }
    result
}

#[cfg(test)]
mod tests;
