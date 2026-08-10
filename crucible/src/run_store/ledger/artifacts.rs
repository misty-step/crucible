use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::model::{
    digest_uri, normalize_digest, ArtifactPath, ArtifactReference, MissingArtifact,
};
use super::CAS_TEMP_COUNTER;
use rusqlite::{params, Connection, TransactionBehavior};

#[derive(Debug)]
pub(crate) struct CreatedCasObject {
    digest: String,
    size_bytes: u64,
    staged_path: PathBuf,
    canonical_path: PathBuf,
    canonical_created: bool,
}

#[derive(Debug)]
struct CasCopy {
    digest: String,
    size_bytes: u64,
}

#[derive(Debug)]
struct StagedCasObject {
    digest: String,
    size_bytes: u64,
    staged_path: PathBuf,
    canonical_path: PathBuf,
}

fn validate_relative_path(path: &Path, field: &str) -> Result<()> {
    if path.is_absolute() {
        bail!("{field} must be relative")
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("{field} contains path traversal")
            }
        }
    }
    if path.as_os_str().is_empty() {
        bail!("{field} must not be empty")
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .with_context(|| format!("opening CAS parent directory {}", path.display()))?
        .sync_all()
        .with_context(|| format!("syncing CAS parent directory {}", path.display()))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn cas_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let hex = normalize_digest(raw, "CAS digest")?;
    Ok(root.join("sha256").join(&hex[..2]).join(&hex[2..]))
}

pub(super) fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file =
        File::open(path).with_context(|| format!("opening artifact {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
            .context("artifact size overflows u64")?;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

pub(super) fn verify_object(path: &Path, expected: &str, expected_size: u64) -> Result<()> {
    let (actual, size) = hash_file(path)?;
    if actual != expected || size != expected_size {
        bail!(
            "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
            path.display()
        )
    }
    Ok(())
}

pub(super) fn copy_cas_object(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(String, u64)> {
    let copied = copy_cas_object_with_status(source, root, expected_digest, expected_size)?;
    Ok((copied.digest, copied.size_bytes))
}

fn copy_cas_object_with_status(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<CasCopy> {
    let (actual, size) = hash_file(source)?;
    let expected_digest = expected_digest
        .map(|value| normalize_digest(value, "artifact sha256"))
        .transpose()?;
    if let Some(expected) = expected_digest.as_deref() {
        if actual != expected {
            bail!(
                "artifact {} digest mismatch: expected {expected}, got {actual}",
                source.display()
            )
        }
    }
    if let Some(expected) = expected_size {
        if expected != size {
            bail!(
                "artifact {} size mismatch: expected {expected}, got {size}",
                source.display()
            )
        }
    }
    let object = cas_path(root, &actual)?;
    if let Some(parent) = object.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating CAS directory {}", parent.display()))?;
    }
    if object.exists() {
        verify_object(&object, &actual, size)?;
        return Ok(CasCopy {
            digest: actual,
            size_bytes: size,
        });
    }
    let (tmp, mut output) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = object.with_file_name(format!(
            ".{}-{}-{nonce}.tmp",
            &actual[2..],
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(output) => break (tmp, output),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS temporary object {}", tmp.display()))
            }
        }
    };
    let result = (|| -> Result<CasCopy> {
        let mut input = File::open(source)?;
        std::io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        drop(output);
        verify_object(&tmp, &actual, size)?;
        match fs::hard_link(&tmp, &object) {
            Ok(()) => {
                if let Some(parent) = object.parent() {
                    if let Err(error) = sync_directory(parent) {
                        let _ = fs::remove_file(&object);
                        return Err(error);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_object(&object, &actual, size)?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("installing CAS object {}", object.display()))
            }
        }
        Ok(CasCopy {
            digest: actual,
            size_bytes: size,
        })
    })();
    let _ = fs::remove_file(&tmp);
    result
}

fn stage_cas_object(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<StagedCasObject> {
    let expected_digest = expected_digest
        .map(|value| normalize_digest(value, "artifact sha256"))
        .transpose()?;
    let staging_root = root.join(".stage");
    fs::create_dir_all(&staging_root)
        .with_context(|| format!("creating CAS staging directory {}", staging_root.display()))?;
    let (staged_path, mut output) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = staging_root.join(format!("{}-{nonce}.stage", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(output) => break (path, output),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS staging object {}", path.display()))
            }
        }
    };
    let result = (|| -> Result<(String, u64, PathBuf)> {
        let mut input =
            File::open(source).with_context(|| format!("opening artifact {}", source.display()))?;
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            output.write_all(&buffer[..read])?;
            size = size
                .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
                .context("artifact size overflows u64")?;
        }
        output.flush()?;
        output.sync_all()?;
        drop(output);
        let actual = format!("{:x}", hasher.finalize());
        if let Some(expected) = expected_digest.as_deref() {
            if actual != expected {
                bail!(
                    "artifact {} digest mismatch: expected {expected}, got {actual}",
                    source.display()
                )
            }
        }
        if let Some(expected) = expected_size {
            if expected != size {
                bail!(
                    "artifact {} size mismatch: expected {expected}, got {size}",
                    source.display()
                )
            }
        }
        verify_object(&staged_path, &actual, size)?;
        let canonical_path = cas_path(root, &actual)?;
        if let Some(parent) = canonical_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating CAS directory {}", parent.display()))?;
        }
        Ok((actual, size, canonical_path))
    })();
    match result {
        Ok((digest, size_bytes, canonical_path)) => Ok(StagedCasObject {
            digest,
            size_bytes,
            staged_path,
            canonical_path,
        }),
        Err(error) => {
            let _ = fs::remove_file(&staged_path);
            Err(error)
        }
    }
}

fn stage_existing_cas_object(
    root: &Path,
    expected_digest: &str,
    expected_size: Option<u64>,
) -> Result<StagedCasObject> {
    let expected = normalize_digest(expected_digest, "artifact sha256")?;
    let canonical_path = cas_path(root, &expected)?;
    let (actual, size) = hash_file(&canonical_path)
        .with_context(|| format!("opening canonical CAS object {}", canonical_path.display()))?;
    if actual != expected {
        bail!(
            "CAS object {} is corrupt (expected sha256:{expected}, got sha256:{actual})",
            canonical_path.display()
        )
    }
    if expected_size.is_some_and(|value| value != size) {
        bail!(
            "CAS object {} has unexpected size {size} (expected {})",
            canonical_path.display(),
            expected_size.unwrap()
        )
    }
    let staged_path = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = canonical_path.with_file_name(format!(
            ".{}-{}-{nonce}.stage",
            &expected[2..],
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(output) => {
                drop(output);
                let _ = fs::remove_file(&path);
                break path;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS staging object {}", path.display()))
            }
        }
    };
    if let Err(error) = fs::hard_link(&canonical_path, &staged_path) {
        let _ = fs::remove_file(&staged_path);
        return Err(error)
            .with_context(|| format!("staging canonical CAS object {}", canonical_path.display()));
    }
    Ok(StagedCasObject {
        digest: expected,
        size_bytes: size,
        staged_path,
        canonical_path,
    })
}
pub(super) fn verify_artifact_references(
    cas_root: &Path,
    references: &[ArtifactReference],
) -> Result<()> {
    for reference in references {
        let digest = normalize_digest(&reference.sha256, "stored artifact sha256")?;
        if reference.cas_uri != digest_uri(&digest) {
            bail!("stored artifact {} URI does not match its digest", digest)
        }
        let object = cas_path(cas_root, &digest)?;
        verify_object(&object, &digest, reference.size_bytes)
            .with_context(|| format!("verifying stored artifact {}", object.display()))?;
    }
    Ok(())
}

fn artifact_reference(
    artifact: &ArtifactPath,
    sha256: String,
    size_bytes: u64,
    source_name: String,
) -> ArtifactReference {
    let cas_uri = digest_uri(&sha256);
    ArtifactReference {
        kind: artifact.kind.clone(),
        sha256,
        size_bytes,
        media_type: artifact
            .media_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        cas_uri,
        source_name: Some(source_name),
        required: artifact.required,
    }
}

pub(super) fn ingest_artifacts(
    source_root: &Path,
    cas_root: &Path,
    paths: &[ArtifactPath],
    created: &mut Vec<CreatedCasObject>,
) -> Result<(Vec<ArtifactReference>, Vec<MissingArtifact>)> {
    if paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let source_root_path = source_root.to_path_buf();
    let canonical_source_root = match fs::canonicalize(source_root) {
        Ok(path) => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "canonicalizing artifact source root {}",
                    source_root.display()
                )
            })
        }
    };
    fs::create_dir_all(cas_root)
        .with_context(|| format!("creating CAS root {}", cas_root.display()))?;
    let mut references = Vec::new();
    let mut missing = Vec::new();
    for artifact in paths {
        validate_relative_path(&artifact.path, "artifact path")?;
        let source = source_root_path.join(&artifact.path);
        let source_name = artifact.path.to_string_lossy().into_owned();
        let staged = match fs::canonicalize(&source) {
            Ok(resolved) => {
                if let Some(root) = canonical_source_root.as_deref() {
                    if !resolved.starts_with(root) {
                        bail!("artifact {} escapes source root", artifact.path.display())
                    }
                }
                Some(stage_cas_object(
                    &resolved,
                    cas_root,
                    artifact.expected_sha256.as_deref(),
                    None,
                )?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(expected) = artifact.expected_sha256.as_deref() {
                    Some(
                        stage_existing_cas_object(cas_root, expected, None).with_context(|| {
                            format!(
                                "reusing CAS artifact {expected} for missing source {}",
                                source.display()
                            )
                        })?,
                    )
                } else if !artifact.required {
                    missing.push(MissingArtifact {
                        kind: artifact.kind.clone(),
                        path: source_name.clone(),
                        reason: "optional artifact is missing".to_string(),
                    });
                    None
                } else {
                    return Err(error)
                        .with_context(|| format!("resolving artifact {}", source.display()));
                }
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("resolving artifact {}", source.display()));
            }
        };
        if let Some(staged) = staged {
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(CreatedCasObject {
                digest: staged.digest,
                size_bytes,
                staged_path: staged.staged_path,
                canonical_path: staged.canonical_path,
                canonical_created: false,
            });
            references.push(artifact_reference(
                artifact,
                digest,
                size_bytes,
                source_name,
            ));
        }
    }
    Ok((references, missing))
}

/// Return the default CAS directory paired with a ledger database.
pub(crate) fn artifacts_root(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("crucible-artifacts")
}

/// Stage report artifacts before the caller opens its SQLite writer transaction.
pub(crate) fn stage_artifacts(
    db_path: &Path,
    paths: &[ArtifactPath],
    created: &mut Vec<CreatedCasObject>,
) -> Result<Vec<ArtifactReference>> {
    let cas_root = artifacts_root(db_path);
    fs::create_dir_all(&cas_root)
        .with_context(|| format!("creating CAS root {}", cas_root.display()))?;
    paths
        .iter()
        .map(|artifact| {
            let source = fs::canonicalize(&artifact.path)
                .with_context(|| format!("resolving artifact {}", artifact.path.display()))?;
            let staged = stage_cas_object(
                &source,
                &cas_root,
                artifact.expected_sha256.as_deref(),
                None,
            )?;
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(CreatedCasObject {
                digest: staged.digest,
                size_bytes,
                staged_path: staged.staged_path,
                canonical_path: staged.canonical_path,
                canonical_created: false,
            });
            Ok(artifact_reference(
                artifact,
                digest,
                size_bytes,
                artifact.path.display().to_string(),
            ))
        })
        .collect()
}

/// Publish private stages while the caller's short writer transaction is open.
pub(crate) fn publish_staged_objects(created: &mut [CreatedCasObject]) -> Result<()> {
    for object in created {
        match fs::hard_link(&object.staged_path, &object.canonical_path) {
            Ok(()) => {
                object.canonical_created = true;
                if let Some(parent) = object.canonical_path.parent() {
                    sync_directory(parent)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_object(&object.canonical_path, &object.digest, object.size_bytes)?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("publishing CAS object {}", object.canonical_path.display())
                })
            }
        }
    }
    Ok(())
}

pub(crate) fn remove_staged_objects(created: &[CreatedCasObject]) -> Result<()> {
    for object in created {
        match fs::remove_file(&object.staged_path) {
            Ok(()) => {
                if let Some(parent) = object.staged_path.parent() {
                    sync_directory(parent)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "removing CAS staging object {}",
                        object.staged_path.display()
                    )
                })
            }
        }
    }
    Ok(())
}

/// Remove private stages and unreferenced canonical objects created by this operation.
pub(crate) fn cleanup_created_objects(db_path: &Path, created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    remove_staged_objects(created)?;
    let mut conn = Connection::open(db_path)
        .with_context(|| format!("opening ledger for CAS cleanup {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .context("setting CAS cleanup sqlite busy_timeout")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("begin CAS cleanup transaction")?;
    for object in created {
        if !object.canonical_created {
            continue;
        }
        let referenced: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM eval_artifacts WHERE sha256 = ?1)",
            params![object.digest],
            |row| row.get(0),
        )?;
        if referenced {
            continue;
        }
        match fs::remove_file(&object.canonical_path) {
            Ok(()) => {
                if let Some(parent) = object.canonical_path.parent() {
                    sync_directory(parent)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "removing unreferenced CAS object {}",
                        object.canonical_path.display()
                    )
                })
            }
        }
    }
    tx.commit().context("commit CAS cleanup transaction")?;
    Ok(())
}
