use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};

use super::filesystem::{open_regular_file_beneath, open_regular_file_no_follow};
use super::model::{
    digest_uri, normalize_digest, ArtifactPath, ArtifactReference, MissingArtifact,
};

mod cas;
mod directory;

pub(super) use cas::{
    cas_path, copy_cas_object, hash_file, resolve_object, scan_cas_objects_no_follow,
};
#[cfg(unix)]
pub(super) use cas::{
    copy_cas_object_to_open_directory, resolve_open_object, scan_open_cas_objects_no_follow,
};
#[cfg(target_os = "linux")]
pub(super) use cas::{open_recovery_root, strict_snapshot_and_remove};
pub(crate) use cas::{publish_staged_objects, remove_staged_objects, CreatedCasObject};

pub(super) fn media_types_compatible(left: &str, right: &str) -> bool {
    left == right || left == "application/octet-stream" || right == "application/octet-stream"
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
        resolve_object(cas_root, &digest, reference.size_bytes).map_err(|error| {
            let message = format!("verifying stored artifact {digest}: {error}");
            error.context(message)
        })?;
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
    ingest_artifacts_after_open(source_root, cas_root, paths, created, |_| Ok(()))
}

fn ingest_artifacts_after_open(
    source_root: &Path,
    cas_root: &Path,
    paths: &[ArtifactPath],
    created: &mut Vec<CreatedCasObject>,
    mut after_open: impl FnMut(&Path) -> Result<()>,
) -> Result<(Vec<ArtifactReference>, Vec<MissingArtifact>)> {
    if paths.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut references = Vec::new();
    let mut missing = Vec::new();
    for artifact in paths {
        let source = source_root.join(&artifact.path);
        let source_name = artifact.path.to_string_lossy().into_owned();
        let staged = match open_regular_file_beneath(source_root, &artifact.path) {
            Ok(file) => {
                after_open(&source)?;
                Some(cas::stage_cas_object(
                    file,
                    &source,
                    cas_root,
                    artifact.expected_sha256.as_deref(),
                    None,
                )?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(expected) = artifact.expected_sha256.as_deref() {
                    Some(
                        cas::stage_existing_cas_object(cas_root, expected, None).map_err(
                            |error| {
                                let message = format!(
                                    "reusing CAS artifact {expected} for missing source {}: {error}",
                                    source.display()
                                );
                                error.context(message)
                            },
                        )?,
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
                        .with_context(|| format!("opening artifact {}", source.display()));
                }
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "opening regular artifact {} beneath {}",
                        artifact.path.display(),
                        source_root.display()
                    )
                });
            }
        };
        if let Some(staged) = staged {
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(staged);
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
    paths
        .iter()
        .map(|artifact| {
            let source = &artifact.path;
            let file = open_regular_file_no_follow(source)
                .with_context(|| format!("opening regular artifact {}", source.display()))?;
            let staged = cas::stage_cas_object(
                file,
                source,
                &cas_root,
                artifact.expected_sha256.as_deref(),
                None,
            )?;
            let digest = staged.digest.clone();
            let size_bytes = staged.size_bytes;
            created.push(staged);
            Ok(artifact_reference(
                artifact,
                digest,
                size_bytes,
                source.display().to_string(),
            ))
        })
        .collect()
}

/// Remove private stages and unreferenced canonical objects created by this operation.
pub(crate) fn cleanup_created_objects(db_path: &Path, created: &[CreatedCasObject]) -> Result<()> {
    if created.is_empty() {
        return Ok(());
    }
    if created[0].publication_guard.is_none()
        && created
            .iter()
            .any(|object| object.canonical_identity.is_some())
    {
        bail!("CAS cleanup is missing its publication guard")
    }
    remove_staged_objects(created)?;
    let unreferenced = {
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening ledger for CAS cleanup {}", db_path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("setting CAS cleanup sqlite busy_timeout")?;
        let mut unreferenced = Vec::new();
        for object in created {
            if object.canonical_identity.is_none() {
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
    let (_, root) = cas::created_root(created)?;
    for object in unreferenced {
        cas::remove_created_canonical_at(&root, object)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
