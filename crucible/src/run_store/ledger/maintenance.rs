use serde::{Deserialize, Serialize};

mod backup;
mod recovery;
#[cfg(target_os = "linux")]
mod restore;
#[cfg(not(target_os = "linux"))]
mod restore {
    use std::path::Path;

    use anyhow::{bail, Result};

    use super::RestoreReport;

    pub(crate) fn restore(
        _backup: &Path,
        _db_path: &Path,
        _artifacts_root: &Path,
    ) -> Result<RestoreReport> {
        bail!("ledger restore is supported only on Linux")
    }
}
#[cfg(target_os = "linux")]
mod restore_validation;
mod stale;
mod verification;

pub(crate) use backup::backup;
pub(crate) use recovery::recover_crash_orphans;
pub(crate) use restore::restore;
pub(crate) use stale::reconcile_stale_attempts;
pub(crate) use verification::verify;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupDatabase {
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BackupArtifact {
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
    media_type: String,
    cas_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BackupManifest {
    schema_version: String,
    database: BackupDatabase,
    pub(super) artifacts: Vec<BackupArtifact>,
    manifest_digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupReport {
    pub schema_version: &'static str,
    pub backup: String,
    pub database_sha256: String,
    pub artifacts: usize,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub schema_version: &'static str,
    pub backup: String,
    pub db: String,
    pub artifacts_root: String,
    pub attempts: usize,
    pub artifacts: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanRecoveryReport {
    pub schema_version: &'static str,
    pub db: String,
    pub artifacts_root: String,
    pub removed_objects: Vec<String>,
    pub retained_objects: Vec<String>,
}
