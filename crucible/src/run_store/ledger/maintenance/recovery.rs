use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use super::super::artifacts::artifacts_root;
#[cfg(target_os = "linux")]
use super::super::artifacts::{open_recovery_root, strict_snapshot_and_remove};
use super::super::SCHEMA_VERSION;
use super::OrphanRecoveryReport;

#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "linux")]
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

#[cfg(target_os = "linux")]
use super::super::filesystem::lock_exclusive;
#[cfg(target_os = "linux")]
use super::verification::{database_integrity, referenced_hashes};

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

    let (mut removed_objects, mut retained_objects) = if let Some(root) = root {
        strict_snapshot_and_remove(&root, root_path, &referenced, &mut observe_before_remove)?
    } else {
        (Vec::new(), Vec::new())
    };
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

#[cfg(all(test, target_os = "linux"))]
mod tests;
