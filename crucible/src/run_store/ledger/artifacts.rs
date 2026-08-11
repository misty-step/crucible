use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use super::model::{
    digest_uri, normalize_digest, ArtifactPath, ArtifactReference, MissingArtifact,
};
use super::CAS_TEMP_COUNTER;
use rusqlite::{params, Connection};

#[derive(Debug)]
pub(crate) struct CreatedCasObject {
    digest: String,
    size_bytes: u64,
    staged_path: PathBuf,
    canonical_path: PathBuf,
    canonical_created: bool,
    publication_guard: Option<CasPublicationGuard>,
}

#[cfg(unix)]
#[derive(Debug)]
struct CasPublicationGuard {
    _directory: File,
}

#[cfg(not(unix))]
#[derive(Debug)]
struct CasPublicationGuard;

#[cfg(unix)]
impl CasPublicationGuard {
    fn acquire(path: &Path) -> Result<Self> {
        let directory = File::open(path)
            .with_context(|| format!("opening CAS publication directory {}", path.display()))?;
        if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("locking CAS publication directory {}", path.display()));
        }
        Ok(Self {
            _directory: directory,
        })
    }
}

#[cfg(not(unix))]
impl CasPublicationGuard {
    fn acquire(_path: &Path) -> Result<Self> {
        Ok(Self)
    }
}

fn publication_lock_path(canonical_path: &Path) -> Result<&Path> {
    canonical_path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .with_context(|| {
            format!(
                "CAS object {} is missing its CAS root",
                canonical_path.display()
            )
        })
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

fn ensure_cas_directory_ancestry(
    cas_root: &Path,
    canonical_path: &Path,
    sync: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let canonical_parent = canonical_path
        .parent()
        .with_context(|| format!("CAS object {} has no parent", canonical_path.display()))?;
    let relative_parent = canonical_parent.strip_prefix(cas_root).with_context(|| {
        format!(
            "CAS object {} is outside root {}",
            canonical_path.display(),
            cas_root.display()
        )
    })?;
    let mut directory = cas_root.to_path_buf();
    for component in relative_parent.components() {
        directory.push(component);
        match fs::create_dir(&directory) {
            Ok(()) => {
                let parent = directory.parent().with_context(|| {
                    format!("CAS directory {} has no parent", directory.display())
                })?;
                sync(parent)?;
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && directory.is_dir() => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS directory {}", directory.display()))
            }
        }
    }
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
    let staged = stage_cas_object(source, root, expected_digest, expected_size)?;
    let digest = staged.digest.clone();
    let size_bytes = staged.size_bytes;
    let mut created = [CreatedCasObject {
        digest,
        size_bytes,
        staged_path: staged.staged_path,
        canonical_path: staged.canonical_path,
        canonical_created: false,
        publication_guard: None,
    }];
    let result = (|| -> Result<()> {
        publish_staged_objects(&mut created)?;
        remove_staged_objects(&created)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = remove_staged_objects(&created);
        if created[0].canonical_created {
            let _ = fs::remove_file(&created[0].canonical_path);
        }
        return Err(error);
    }
    Ok((created[0].digest.clone(), created[0].size_bytes))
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
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&staging_root).with_context(|| {
                    format!(
                        "recreating CAS staging directory {}",
                        staging_root.display()
                    )
                })?;
                continue;
            }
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
            let _ = remove_empty_stage_directory(&staging_root);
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
                publication_guard: None,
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
                publication_guard: None,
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

/// Publish private stages before the caller opens its short writer transaction.
pub(crate) fn publish_staged_objects(created: &mut [CreatedCasObject]) -> Result<()> {
    publish_staged_objects_with_sync(created, sync_directory)
}

pub(super) fn publish_staged_objects_with_sync(
    created: &mut [CreatedCasObject],
    mut sync: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    let lock_path = publication_lock_path(&created[0].canonical_path)?.to_path_buf();
    for object in &created[1..] {
        let object_lock_path = publication_lock_path(&object.canonical_path)?;
        if object_lock_path != lock_path {
            bail!("CAS publication cannot span multiple roots")
        }
    }
    if created[0].publication_guard.is_none() {
        created[0].publication_guard = Some(CasPublicationGuard::acquire(&lock_path)?);
    }
    for object in created {
        ensure_cas_directory_ancestry(&lock_path, &object.canonical_path, &mut sync)?;
        match fs::hard_link(&object.staged_path, &object.canonical_path) {
            Ok(()) => {
                object.canonical_created = true;
                if let Some(parent) = object.canonical_path.parent() {
                    sync(parent)?;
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

fn remove_empty_stage_directory(path: &Path) -> Result<()> {
    if path
        .file_name()
        .map(|name| name != ".stage")
        .unwrap_or(true)
    {
        return Ok(());
    }
    match fs::remove_dir(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!("removing empty CAS staging directory {}", path.display())
            })
        }
    }
    Ok(())
}

pub(crate) fn remove_staged_objects(created: &[CreatedCasObject]) -> Result<()> {
    for object in created {
        let parent = object.staged_path.parent();
        match fs::remove_file(&object.staged_path) {
            Ok(()) => {
                if let Some(parent) = parent {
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
        if let Some(parent) = parent {
            remove_empty_stage_directory(parent)?;
        }
    }
    Ok(())
}

/// Remove private stages and unreferenced canonical objects created by this operation.
pub(crate) fn cleanup_created_objects(db_path: &Path, created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    if created[0].publication_guard.is_none()
        && created.iter().any(|object| object.canonical_created)
    {
        bail!("CAS cleanup is missing its publication guard")
    }
    let unreferenced = {
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening ledger for CAS cleanup {}", db_path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("setting CAS cleanup sqlite busy_timeout")?;
        let mut unreferenced = Vec::new();
        for object in created {
            if !object.canonical_created {
                continue;
            }

            let referenced: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM eval_artifacts WHERE sha256 = ?1)",
                params![object.digest],
                |row| row.get(0),
            )?;
            if !referenced {
                unreferenced.push(object);
            }
        }
        unreferenced
    };
    for object in unreferenced {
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
    Ok(())
}
