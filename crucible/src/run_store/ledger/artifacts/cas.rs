use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

#[cfg(unix)]
use super::super::filesystem::lock_exclusive;
#[cfg(target_os = "linux")]
use super::super::filesystem::{
    entry_names, open_directory, open_directory_at, open_file_at, remove_at, sync_directory,
};
use super::super::filesystem::{file_identity, open_regular_file_no_follow, FileIdentity};
use super::super::model::normalize_digest;
use super::super::CAS_TEMP_COUNTER;
use super::directory::CasDirectory;
pub(super) const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

fn open_or_create_cas_root(
    root: &Path,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CasDirectory> {
    let Some(name) = root.file_name() else {
        return CasDirectory::open(root);
    };
    let parent_path = root
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = CasDirectory::open(parent_path).with_context(|| {
        format!(
            "opening CAS root parent {} without following symlinks",
            parent_path.display()
        )
    })?;
    parent.ensure_child(name, observe)
}

#[cfg(test)]
pub(crate) fn ensure_cas_staging_ancestry_with_sync(
    root: &Path,
    mut observe: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let root = open_or_create_cas_root(root, &mut observe)?;
    root.ensure_child(OsStr::new(".stage"), &mut observe)?;
    Ok(())
}

fn scan_cas_directory(root: &CasDirectory) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let sha = match root.open_child(OsStr::new("sha256")) {
        Ok(sha) => sha,
        Err(error) if error_is_not_found(&error) => return Ok(found),
        Err(error) => return Err(error),
    };
    for prefix_name in sha.entry_names()? {
        let prefix_text = prefix_name.to_string_lossy();
        if prefix_text.len() != 2 || !prefix_text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let Some(prefix) = sha.try_open_entry_directory(&prefix_name)? else {
            continue;
        };
        for object_name in prefix.entry_names()? {
            if !prefix.entry_is_regular_file(&object_name)? {
                continue;
            }
            let suffix = object_name.to_string_lossy();
            let hex = format!("{prefix_text}{suffix}").to_ascii_lowercase();
            if hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                found.insert(hex);
            }
        }
    }
    Ok(found)
}

pub(crate) fn scan_cas_objects_no_follow(root: &Path) -> Result<BTreeSet<String>> {
    let root = match CasDirectory::open(root) {
        Ok(root) => root,
        Err(error) if error_is_not_found(&error) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    scan_cas_directory(&root)
}

#[cfg(unix)]
pub(crate) fn scan_open_cas_objects_no_follow(
    directory: &File,
    display_path: &Path,
) -> Result<(Vec<OsString>, BTreeSet<String>)> {
    let root = CasDirectory::from_open(directory, display_path)?;
    Ok((root.entry_names()?, scan_cas_directory(&root)?))
}

#[derive(Debug)]
pub(crate) struct CreatedCasObject {
    pub(super) digest: String,
    pub(super) size_bytes: u64,
    staged_path: PathBuf,
    staged_identity: FileIdentity,
    staged_parent_identity: FileIdentity,
    canonical_path: PathBuf,
    pub(super) canonical_identity: Option<FileIdentity>,
    canonical_file: Option<File>,
    pub(super) publication_guard: Option<CasPublicationGuard>,
}

#[derive(Debug)]
pub(super) struct CasPublicationGuard {
    directory: CasDirectory,
}

impl CasPublicationGuard {
    fn lock(directory: CasDirectory) -> Result<Self> {
        #[cfg(unix)]
        lock_exclusive(&directory.file).with_context(|| {
            format!(
                "locking CAS publication directory {}",
                directory.path.display()
            )
        })?;
        Ok(Self { directory })
    }

    fn acquire(path: &Path) -> Result<Self> {
        Self::lock(
            CasDirectory::open(path)
                .with_context(|| format!("opening CAS publication directory {}", path.display()))?,
        )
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

fn ensure_cas_directory_ancestry(
    root: &CasDirectory,
    digest: &str,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CasDirectory> {
    let sha = root.ensure_child(OsStr::new("sha256"), observe)?;
    sha.ensure_child(OsStr::new(&digest[..2]), observe)
}

pub(crate) fn cas_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let hex = normalize_digest(raw, "CAS digest")?;
    Ok(root.join("sha256").join(&hex[..2]).join(&hex[2..]))
}

pub(crate) fn hash_open_file(mut file: File) -> Result<(String, u64)> {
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

pub(crate) fn hash_file(path: &Path) -> Result<(String, u64)> {
    let file = open_regular_file_no_follow(path)
        .with_context(|| format!("opening regular artifact {}", path.display()))?;
    hash_open_file(file)
}
fn enforce_artifact_size(path: &Path, size: u64) -> Result<()> {
    if size > MAX_ARTIFACT_BYTES {
        bail!(
            "artifact {} exceeds maximum size of {MAX_ARTIFACT_BYTES} bytes (observed {size})",
            path.display()
        )
    }
    Ok(())
}

fn stream_artifact(
    mut source: impl Read,
    source_path: &Path,
    mut destination: impl Write,
) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size = size
            .checked_add(u64::try_from(read).context("artifact size exceeds u64")?)
            .context("artifact size overflows u64")?;
        enforce_artifact_size(source_path, size)?;
        hasher.update(&buffer[..read]);
        destination.write_all(&buffer[..read])?;
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

fn verify_open_object(
    directory: &CasDirectory,
    name: &OsStr,
    path: &Path,
    expected: &str,
    expected_size: u64,
) -> Result<()> {
    let file = match directory.open_file(name) {
        Ok(file) => file,
        Err(error) if error_is_not_found(&error) => {
            return Err(error).with_context(|| format!("CAS object {} is missing", path.display()))
        }
        Err(error) => return Err(error),
    };
    let (actual, size) = hash_open_file(file)?;
    if actual != expected || size != expected_size {
        bail!(
            "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
            path.display()
        )
    }
    Ok(())
}

fn resolve_object_in(root: &CasDirectory, raw: &str, expected_size: u64) -> Result<PathBuf> {
    let digest = normalize_digest(raw, "CAS digest")?;
    let path = cas_path(&root.path, &digest)?;
    let result = (|| -> Result<()> {
        let sha = root.open_child(OsStr::new("sha256"))?;
        let shard = sha.open_child(OsStr::new(&digest[..2]))?;
        verify_open_object(
            &shard,
            OsStr::new(&digest[2..]),
            &path,
            &digest,
            expected_size,
        )
    })();
    match result {
        Ok(()) => Ok(path),
        Err(error) if error_is_not_found(&error) => {
            Err(error).with_context(|| format!("CAS object {} is missing", path.display()))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn resolve_object(root: &Path, raw: &str, expected_size: u64) -> Result<PathBuf> {
    let digest = normalize_digest(raw, "CAS digest")?;
    let root_directory =
        CasDirectory::open(root).with_context(|| format!("opening CAS root {}", root.display()))?;
    resolve_object_in(&root_directory, &digest, expected_size)
}

#[cfg(unix)]
pub(crate) fn resolve_open_object(
    directory: &File,
    display_path: &Path,
    raw: &str,
    expected_size: u64,
) -> Result<PathBuf> {
    resolve_object_in(
        &CasDirectory::from_open(directory, display_path)?,
        raw,
        expected_size,
    )
}

fn finish_cas_copy(created: CreatedCasObject) -> Result<(String, u64)> {
    let mut created = [created];
    let result = (|| -> Result<()> {
        publish_staged_objects(&mut created)?;
        remove_staged_objects(&created)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = remove_staged_objects(&created);
        let _ = remove_created_canonical(&created[0]);
        return Err(error);
    }
    Ok((created[0].digest.clone(), created[0].size_bytes))
}

pub(crate) fn copy_cas_object(
    source: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(String, u64)> {
    let input = open_regular_file_no_follow(source)
        .with_context(|| format!("opening regular artifact {}", source.display()))?;
    finish_cas_copy(stage_cas_object(
        input,
        source,
        root,
        expected_digest,
        expected_size,
    )?)
}

#[cfg(unix)]
pub(crate) fn copy_cas_object_to_open_directory(
    source: &Path,
    directory: &File,
    display_path: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<(String, u64)> {
    let input = open_regular_file_no_follow(source)
        .with_context(|| format!("opening regular artifact {}", source.display()))?;
    let root = CasDirectory::from_open(directory, display_path)?;
    let mut created = stage_cas_object_in(
        input,
        source,
        root.try_clone()?,
        expected_digest,
        expected_size,
        &mut |_| Ok(()),
    )?;
    created.publication_guard = Some(CasPublicationGuard::lock(root)?);
    finish_cas_copy(created)
}

fn ignore_cas_observation(_: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn stage_cas_object(
    source: File,
    source_path: &Path,
    root: &Path,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
) -> Result<CreatedCasObject> {
    let mut observe = ignore_cas_observation;
    let root_directory = open_or_create_cas_root(root, &mut observe)?;
    stage_cas_object_in(
        source,
        source_path,
        root_directory,
        expected_digest,
        expected_size,
        &mut observe,
    )
}

fn stage_cas_object_in(
    source: File,
    source_path: &Path,
    root_directory: CasDirectory,
    expected_digest: Option<&str>,
    expected_size: Option<u64>,
    observe: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<CreatedCasObject> {
    let expected_digest = expected_digest
        .map(|value| normalize_digest(value, "artifact sha256"))
        .transpose()?;
    if let Some(expected_size) = expected_size {
        enforce_artifact_size(source_path, expected_size)?;
    }
    enforce_artifact_size(source_path, source.metadata()?.len())?;
    let staging_directory = root_directory.ensure_child(OsStr::new(".stage"), observe)?;
    let staged_parent_identity = staging_directory.identity()?;
    let (staged_name, staged_path, mut output) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{nonce}.stage", std::process::id());
        let path = staging_directory.path.join(&name);
        match staging_directory.create_file_new(OsStr::new(&name)) {
            Ok(output) => break (name, path, output),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating CAS staging object {}", path.display()))
            }
        }
    };
    let result = (|| -> Result<(String, u64, PathBuf)> {
        let (actual, size) = stream_artifact(source, source_path, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        staging_directory.sync(observe)?;
        if let Some(expected) = expected_digest.as_deref() {
            if actual != expected {
                bail!(
                    "artifact {} digest mismatch: expected {expected}, got {actual}",
                    source_path.display()
                )
            }
        }
        if let Some(expected) = expected_size {
            if expected != size {
                bail!(
                    "artifact {} size mismatch: expected {expected}, got {size}",
                    source_path.display()
                )
            }
        }
        verify_open_object(
            &staging_directory,
            OsStr::new(&staged_name),
            &staged_path,
            &actual,
            size,
        )?;
        let canonical_path = cas_path(&root_directory.path, &actual)?;
        Ok((actual, size, canonical_path))
    })();
    let staged_identity = file_identity(&output.metadata()?);
    drop(output);
    match result {
        Ok((digest, size_bytes, canonical_path)) => Ok(CreatedCasObject {
            digest,
            size_bytes,
            staged_path,
            staged_identity,
            staged_parent_identity,
            canonical_path,
            canonical_identity: None,
            canonical_file: None,
            publication_guard: None,
        }),
        Err(error) => {
            let _ = staging_directory.remove_file_if_identity(
                OsStr::new(&staged_name),
                staged_identity,
                &mut |_| Ok(()),
            );
            let _ = root_directory.remove_dir_if_identity(
                OsStr::new(".stage"),
                staged_parent_identity,
                &mut |_| Ok(()),
            );
            Err(error)
        }
    }
}

pub(super) fn stage_existing_cas_object(
    root: &Path,
    expected_digest: &str,
    expected_size: Option<u64>,
) -> Result<CreatedCasObject> {
    let expected = normalize_digest(expected_digest, "artifact sha256")?;
    let canonical_path = cas_path(root, &expected)?;
    let opened = (|| -> Result<(CasDirectory, File)> {
        let root_directory = CasDirectory::open(root)
            .with_context(|| format!("opening CAS root {}", root.display()))?;
        let sha = root_directory.open_child(OsStr::new("sha256"))?;
        let shard = sha.open_child(OsStr::new(&expected[..2]))?;
        let canonical_file = shard.open_file(OsStr::new(&expected[2..]))?;
        Ok((shard, canonical_file))
    })();
    let (shard, mut canonical_file) = match opened {
        Ok(opened) => opened,
        Err(error) if error_is_not_found(&error) => {
            return Err(error).with_context(|| {
                format!(
                    "canonical CAS object {} is missing",
                    canonical_path.display()
                )
            })
        }
        Err(error) => return Err(error),
    };
    let canonical_name = OsStr::new(&expected[2..]);
    let canonical_metadata = canonical_file.metadata()?;
    if let Some(expected_size) = expected_size {
        enforce_artifact_size(&canonical_path, expected_size)?;
    }
    enforce_artifact_size(&canonical_path, canonical_metadata.len())?;
    let (actual, size) = stream_artifact(&mut canonical_file, &canonical_path, std::io::sink())?;
    match expected_size {
        Some(expected_size) if actual != expected || size != expected_size => {
            bail!(
                "CAS object {} is corrupt (expected sha256:{expected} / {expected_size}, got sha256:{actual} / {size})",
                canonical_path.display()
            )
        }
        None if actual != expected => {
            bail!(
                "CAS object {} is corrupt (expected sha256:{expected}, got sha256:{actual})",
                canonical_path.display()
            )
        }
        _ => {}
    }
    let (staged_name, staged_path) = loop {
        let nonce = CAS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{}-{}-{nonce}.stage", &expected[2..], std::process::id());
        let path = shard.path.join(&name);
        match shard.hard_link(canonical_name, &shard, OsStr::new(&name)) {
            Ok(()) => break (name, path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| {
                    format!(
                        "canonical CAS object {} is missing",
                        canonical_path.display()
                    )
                })
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("staging canonical CAS object {}", canonical_path.display())
                })
            }
        }
    };
    shard.sync(&mut |_| Ok(()))?;
    let canonical_identity = file_identity(&canonical_file.metadata()?);
    let staged_file = shard.open_file(OsStr::new(&staged_name))?;
    let staged_identity = file_identity(&staged_file.metadata()?);
    if staged_identity != canonical_identity {
        let _ =
            shard.remove_file_if_identity(OsStr::new(&staged_name), staged_identity, &mut |_| {
                Ok(())
            });
        bail!(
            "canonical CAS object {} changed while staging",
            canonical_path.display()
        )
    }
    Ok(CreatedCasObject {
        digest: expected,
        size_bytes: size,
        staged_path,
        staged_identity,
        staged_parent_identity: shard.identity()?,
        canonical_path,
        canonical_identity: None,
        canonical_file: None,
        publication_guard: None,
    })
}

/// Publish private stages before the caller opens its short writer transaction.
pub(crate) fn publish_staged_objects(created: &mut [CreatedCasObject]) -> Result<()> {
    publish_staged_objects_with_sync(created, |_| Ok(()))
}

pub(crate) fn publish_staged_objects_with_sync(
    created: &mut [CreatedCasObject],
    mut observe: impl FnMut(&Path) -> Result<()>,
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
    let root = created[0]
        .publication_guard
        .as_ref()
        .context("CAS publication guard is missing")?
        .directory
        .try_clone()?;
    for object in created {
        let shard = ensure_cas_directory_ancestry(&root, &object.digest, &mut observe)?;
        let staged_parent_path = object
            .staged_path
            .parent()
            .with_context(|| format!("CAS stage {} has no parent", object.staged_path.display()))?;
        let staged_relative = staged_parent_path
            .strip_prefix(&lock_path)
            .with_context(|| {
                format!(
                    "CAS stage {} is outside root {}",
                    object.staged_path.display(),
                    lock_path.display()
                )
            })?;
        let staged_parent = root.open_descendant(staged_relative)?;
        if staged_parent.identity()? != object.staged_parent_identity {
            bail!(
                "CAS staging directory {} was replaced",
                staged_parent_path.display()
            )
        }
        let staged_name = object
            .staged_path
            .file_name()
            .with_context(|| format!("CAS stage {} has no name", object.staged_path.display()))?;
        let staged_file = staged_parent.open_file(staged_name)?;
        if file_identity(&staged_file.metadata()?) != object.staged_identity {
            bail!(
                "CAS staging object {} was replaced",
                object.staged_path.display()
            )
        }
        let canonical_name = OsStr::new(&object.digest[2..]);
        match staged_parent.hard_link(staged_name, &shard, canonical_name) {
            Ok(()) => {
                verify_open_object(
                    &shard,
                    canonical_name,
                    &object.canonical_path,
                    &object.digest,
                    object.size_bytes,
                )?;
                let canonical_file = shard.open_file(canonical_name)?;
                let canonical_identity = file_identity(&canonical_file.metadata()?);
                object.staged_identity = canonical_identity;
                object.canonical_file = Some(canonical_file);
                object.canonical_identity = Some(canonical_identity);
                shard.sync(&mut observe)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_open_object(
                    &shard,
                    canonical_name,
                    &object.canonical_path,
                    &object.digest,
                    object.size_bytes,
                )?;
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

fn error_is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

pub(super) fn created_root(created: &[CreatedCasObject]) -> Result<(PathBuf, CasDirectory)> {
    let first = created.first().context("CAS object set is empty")?;
    let root_path = publication_lock_path(&first.canonical_path)?.to_path_buf();
    for object in &created[1..] {
        if publication_lock_path(&object.canonical_path)? != root_path {
            bail!("CAS object set cannot span multiple roots")
        }
    }
    let root = if let Some(guard) = first.publication_guard.as_ref() {
        guard.directory.try_clone()?
    } else {
        CasDirectory::open(&root_path)?
    };
    Ok((root_path, root))
}

pub(crate) fn remove_staged_objects(created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    let (root_path, root) = created_root(created)?;
    for object in created {
        let parent_path = object
            .staged_path
            .parent()
            .with_context(|| format!("CAS stage {} has no parent", object.staged_path.display()))?;
        let relative = parent_path.strip_prefix(&root_path).with_context(|| {
            format!(
                "CAS stage {} is outside root {}",
                object.staged_path.display(),
                root_path.display()
            )
        })?;
        let parent = match root.open_descendant(relative) {
            Ok(parent) => parent,
            Err(error) if error_is_not_found(&error) => continue,
            Err(error) => return Err(error),
        };
        if parent.identity()? != object.staged_parent_identity {
            continue;
        }
        let name = object
            .staged_path
            .file_name()
            .with_context(|| format!("CAS stage {} has no name", object.staged_path.display()))?;
        parent.remove_file_if_identity(name, object.staged_identity, &mut |_| Ok(()))?;
        if relative == Path::new(".stage") {
            root.remove_dir_if_identity(
                OsStr::new(".stage"),
                object.staged_parent_identity,
                &mut |_| Ok(()),
            )?;
        }
    }
    Ok(())
}

pub(super) fn remove_created_canonical_at(
    root: &CasDirectory,
    object: &CreatedCasObject,
) -> Result<()> {
    let Some(expected) = object.canonical_identity else {
        return Ok(());
    };
    let expected = object
        .canonical_file
        .as_ref()
        .map(|file| file.metadata().map(|metadata| file_identity(&metadata)))
        .transpose()?
        .unwrap_or(expected);
    let sha = match root.open_child(OsStr::new("sha256")) {
        Ok(sha) => sha,
        Err(error) if error_is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let shard = match sha.open_child(OsStr::new(&object.digest[..2])) {
        Ok(shard) => shard,
        Err(error) if error_is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    shard.remove_file_if_identity(OsStr::new(&object.digest[2..]), expected, &mut |_| Ok(()))?;
    Ok(())
}

fn remove_created_canonical(object: &CreatedCasObject) -> Result<()> {
    let root_path = publication_lock_path(&object.canonical_path)?;
    let root = if let Some(guard) = object.publication_guard.as_ref() {
        guard.directory.try_clone()?
    } else {
        CasDirectory::open(root_path)?
    };
    remove_created_canonical_at(&root, object)
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Candidate {
    digest: String,
    identity: FileIdentity,
    shard_identity: FileIdentity,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Scan {
    sha_identity: Option<FileIdentity>,
    candidates: Vec<Candidate>,
}

#[cfg(target_os = "linux")]
pub(crate) fn strict_snapshot_and_remove(
    root: &File,
    root_path: &Path,
    referenced: &BTreeSet<String>,
    mut observe_before_remove: impl FnMut(&Path) -> Result<()>,
) -> Result<(Vec<String>, Vec<String>)> {
    let root_identity = file_identity(&root.metadata()?);
    let scan = scan_root(root, root_path)?;
    validate_scan(root_path, root_identity, &scan)?;

    let mut retained = Vec::new();
    for candidate in &scan.candidates {
        open_candidate(root_path, root_identity, scan.sha_identity, candidate).map(drop)?;
        if referenced.contains(&candidate.digest) {
            retained.push(candidate.digest.clone());
        }
    }

    let mut removed = Vec::new();
    for candidate in scan
        .candidates
        .iter()
        .filter(|candidate| !referenced.contains(&candidate.digest))
    {
        let path = root_path
            .join("sha256")
            .join(&candidate.digest[..2])
            .join(&candidate.digest[2..]);
        observe_before_remove(&path)?;
        remove_candidate(root_path, root_identity, scan.sha_identity, candidate)?;
        removed.push(candidate.digest.clone());
    }
    Ok((removed, retained))
}

#[cfg(target_os = "linux")]
fn validate_root_path(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() {
        bail!("CAS recovery root must not be empty")
    }
    let mut named_components = 0_usize;
    for component in root.components() {
        match component {
            Component::Normal(_) => named_components += 1,
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => bail!("CAS recovery root must not contain parent traversal"),
            Component::Prefix(_) => bail!("CAS recovery root contains an unsupported prefix"),
        }
    }
    if named_components == 0 {
        bail!("CAS recovery root must name a dedicated directory")
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn open_recovery_root(root: &Path) -> Result<Option<File>> {
    validate_root_path(root)?;
    let anchor = if root.is_absolute() {
        Path::new("/")
    } else {
        Path::new(".")
    };
    let mut directory = open_directory(anchor)
        .with_context(|| format!("opening CAS recovery ancestry {}", root.display()))?;
    for component in root.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        directory = match open_directory_at(&directory, name) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "opening CAS recovery root {} without following symlinks",
                        root.display()
                    )
                })
            }
        };
    }
    Ok(Some(directory))
}

#[cfg(target_os = "linux")]
fn scan_root(root: &File, root_path: &Path) -> Result<Scan> {
    let mut names = sorted_entry_names(root, root_path)?;
    let has_sha = names
        .iter()
        .any(|name| name.as_os_str() == OsStr::new("sha256"));
    for name in names.drain(..) {
        match name.as_os_str() {
            name if name == OsStr::new("sha256") => {}
            name if name == OsStr::new(".stage") => {
                open_directory_at(root, name).with_context(|| {
                    format!(
                        "CAS recovery root {} has an unsafe .stage entry",
                        root_path.display()
                    )
                })?;
            }
            _ => bail!(
                "CAS recovery root {} contains unexpected entry {}",
                root_path.display(),
                name.to_string_lossy()
            ),
        }
    }
    if !has_sha {
        return Ok(Scan {
            sha_identity: None,
            candidates: Vec::new(),
        });
    }

    let sha = open_directory_at(root, OsStr::new("sha256")).with_context(|| {
        format!(
            "opening CAS recovery directory {}/sha256 without following symlinks",
            root_path.display()
        )
    })?;
    let sha_identity = file_identity(&sha.metadata()?);
    let sha_path = root_path.join("sha256");
    let mut candidates = Vec::new();
    for shard_name in sorted_entry_names(&sha, &sha_path)? {
        let prefix = exact_lower_hex(&shard_name, 2, "CAS shard")?;
        let shard_path = sha_path.join(&shard_name);
        let shard = open_directory_at(&sha, &shard_name).with_context(|| {
            format!(
                "opening CAS shard {} without following symlinks",
                shard_path.display()
            )
        })?;
        let shard_identity = file_identity(&shard.metadata()?);
        for object_name in sorted_entry_names(&shard, &shard_path)? {
            let suffix = exact_lower_hex(&object_name, 62, "CAS object")?;
            let object_path = shard_path.join(&object_name);
            let object = open_file_at(&shard, &object_name).with_context(|| {
                format!(
                    "opening CAS object {} without following symlinks",
                    object_path.display()
                )
            })?;
            let metadata = object.metadata()?;
            if !metadata.is_file() {
                bail!("CAS object {} is not a regular file", object_path.display())
            }
            candidates.push(Candidate {
                digest: format!("{prefix}{suffix}"),
                identity: file_identity(&metadata),
                shard_identity,
            });
        }
    }
    Ok(Scan {
        sha_identity: Some(sha_identity),
        candidates,
    })
}

#[cfg(target_os = "linux")]
fn sorted_entry_names(directory: &File, path: &Path) -> Result<Vec<OsString>> {
    let mut names = entry_names(directory)
        .with_context(|| format!("reading CAS recovery directory {}", path.display()))?;
    names.sort();
    Ok(names)
}

#[cfg(target_os = "linux")]
fn exact_lower_hex(name: &OsStr, length: usize, subject: &str) -> Result<String> {
    let value = name
        .to_str()
        .with_context(|| format!("{subject} name is not UTF-8"))?;
    if value.len() != length
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        bail!("{subject} name {value:?} is not canonical lowercase hexadecimal")
    }
    Ok(value.to_string())
}

#[cfg(target_os = "linux")]
fn validate_scan(root_path: &Path, root_identity: FileIdentity, scan: &Scan) -> Result<()> {
    let root = same_root(root_path, root_identity)?;
    match scan.sha_identity {
        Some(expected) => {
            let sha = open_directory_at(&root, OsStr::new("sha256"))
                .context("CAS sha256 directory changed during recovery")?;
            if file_identity(&sha.metadata()?) != expected {
                bail!("CAS sha256 directory changed during recovery")
            }
        }
        None => match open_directory_at(&root, OsStr::new("sha256")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => bail!("CAS sha256 directory appeared during recovery"),
            Err(error) => {
                return Err(error).context("checking CAS sha256 directory during recovery")
            }
        },
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn same_root(root_path: &Path, expected: FileIdentity) -> Result<File> {
    let root = open_recovery_root(root_path)?
        .with_context(|| format!("CAS recovery root {} disappeared", root_path.display()))?;
    if file_identity(&root.metadata()?) != expected {
        bail!("CAS recovery root {} changed", root_path.display())
    }
    Ok(root)
}

#[cfg(target_os = "linux")]
fn open_candidate(
    root_path: &Path,
    root_identity: FileIdentity,
    sha_identity: Option<FileIdentity>,
    candidate: &Candidate,
) -> Result<(File, File)> {
    let root = same_root(root_path, root_identity)?;
    let expected_sha = sha_identity.context("CAS sha256 directory disappeared during recovery")?;
    let sha = open_directory_at(&root, OsStr::new("sha256"))
        .context("CAS sha256 directory changed during recovery")?;
    if file_identity(&sha.metadata()?) != expected_sha {
        bail!("CAS sha256 directory changed during recovery")
    }
    let shard = open_directory_at(&sha, OsStr::new(&candidate.digest[..2])).with_context(|| {
        format!(
            "CAS shard {} changed during recovery",
            &candidate.digest[..2]
        )
    })?;
    if file_identity(&shard.metadata()?) != candidate.shard_identity {
        bail!(
            "CAS shard {} changed during recovery",
            &candidate.digest[..2]
        )
    }
    let object = open_file_at(&shard, OsStr::new(&candidate.digest[2..]))
        .with_context(|| format!("CAS object {} changed during recovery", candidate.digest))?;
    let metadata = object.metadata()?;
    if !metadata.is_file() || file_identity(&metadata) != candidate.identity {
        bail!("CAS object {} changed during recovery", candidate.digest)
    }
    Ok((shard, object))
}

#[cfg(target_os = "linux")]
fn remove_candidate(
    root_path: &Path,
    root_identity: FileIdentity,
    sha_identity: Option<FileIdentity>,
    candidate: &Candidate,
) -> Result<()> {
    let (shard, object) = open_candidate(root_path, root_identity, sha_identity, candidate)?;
    drop(object);
    remove_at(&shard, OsStr::new(&candidate.digest[2..]), false)
        .with_context(|| format!("removing crash-orphan CAS object {}", candidate.digest))?;
    sync_directory(
        &shard,
        &root_path.join("sha256").join(&candidate.digest[..2]),
        "CAS recovery shard",
    )?;
    Ok(())
}
