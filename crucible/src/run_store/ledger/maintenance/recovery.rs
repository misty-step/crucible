use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use super::super::artifacts::artifacts_root;
use super::super::SCHEMA_VERSION;
use super::OrphanRecoveryReport;

#[cfg(target_os = "linux")]
use std::ffi::{OsStr, OsString};
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::path::Component;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "linux")]
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

#[cfg(target_os = "linux")]
use super::super::filesystem::{
    entry_names, file_identity, lock_exclusive, open_directory, open_directory_at, open_file_at,
    remove_at, sync_directory, FileIdentity,
};
#[cfg(target_os = "linux")]
use super::verification::{database_integrity, referenced_hashes};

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

/// Remove complete CAS objects that no committed artifact row references.
///
/// The CAS publication lock and an immediate SQLite transaction preserve the
/// publication-before-commit ordering while recovery takes its snapshot.
pub(crate) fn recover_crash_orphans(
    db_path: &Path,
    artifact_root: Option<&Path>,
) -> Result<OrphanRecoveryReport> {
    let root = artifact_root
        .map(PathBuf::from)
        .unwrap_or_else(|| artifacts_root(db_path));

    #[cfg(target_os = "linux")]
    {
        recover_crash_orphans_with(db_path, &root, |_| Ok(()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (db_path, root);
        bail!("CAS recovery requires Linux descriptor-relative filesystem support")
    }
}

#[cfg(target_os = "linux")]
fn recover_crash_orphans_with(
    db_path: &Path,
    root_path: &Path,
    mut observe_before_remove: impl FnMut(&Path) -> Result<()>,
) -> Result<OrphanRecoveryReport> {
    let root = open_recovery_root(root_path)?;
    if let Some(root) = root.as_ref() {
        lock_exclusive(root)
            .with_context(|| format!("locking CAS root {} for recovery", root_path.display()))?;
    }

    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("opening ledger for CAS recovery {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .context("setting CAS recovery sqlite busy_timeout")?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("locking ledger for CAS recovery")?;
    let integrity = database_integrity(&tx)?;
    if integrity != "ok" {
        bail!("ledger integrity check failed before CAS recovery: {integrity}")
    }
    let referenced = referenced_hashes(&tx)?;

    let mut removed_objects = Vec::new();
    let mut retained_objects = Vec::new();
    if let Some(root) = root {
        let root_identity = file_identity(&root.metadata()?);
        let scan = scan_root(&root, root_path)?;
        validate_scan(root_path, root_identity, &scan)?;
        for candidate in &scan.candidates {
            open_candidate(root_path, root_identity, scan.sha_identity, candidate).map(drop)?;
            if referenced.contains(&candidate.digest) {
                retained_objects.push(candidate.digest.clone());
            }
        }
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
            removed_objects.push(candidate.digest.clone());
        }
    }
    tx.commit().context("releasing ledger CAS recovery lock")?;
    removed_objects.sort();
    retained_objects.sort();
    Ok(OrphanRecoveryReport {
        schema_version: SCHEMA_VERSION,
        db: db_path.display().to_string(),
        artifacts_root: root_path.display().to_string(),
        removed_objects,
        retained_objects,
    })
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
fn open_recovery_root(root: &Path) -> Result<Option<File>> {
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

#[cfg(all(test, target_os = "linux"))]
mod tests;
