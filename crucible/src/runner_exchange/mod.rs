//! Bounded stdio transport for the v1 runner exchange envelope.

use std::collections::BTreeMap;
#[cfg(target_os = "macos")]
use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crucible_core::{
    harbor_outcome, harbor_reliability_policy, is_hex_len, validate_harbor_trial_identity,
    EvidenceReference, ExchangeError, ExchangeResultProvenance, ExchangeStatus, ExchangeUsage,
    HarborOutcome, NetworkAuthority, RunnerExchangeRequest, RunnerExchangeResult,
    HARBOR_TRIAL_RECEIPT_SCHEMA, RUNNER_EXCHANGE_RESULT_SCHEMA,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

pub(crate) fn canonical_json_sha256<T: Serialize + ?Sized>(
    value: &T,
    label: &str,
) -> Result<String> {
    let bytes =
        serde_json::to_vec(value).with_context(|| format!("serializing canonical {label}"))?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_CAPTURE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_INPUT_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TIMEOUT_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const TRANSCRIPT_RELATIVE: &str = ".crucible/runner-transcript.json";
const ISOLATION_DIR: &str = ".crucible";
const AMBIENT_CREDENTIALS: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "GOOGLE_API_KEY",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NPM_TOKEN",
    "HF_TOKEN",
];

#[derive(Debug)]
struct StorageLimitExceeded;
impl std::fmt::Display for StorageLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("storage limit exceeded while writing driver evidence")
    }
}
impl std::error::Error for StorageLimitExceeded {}

#[derive(Debug)]
struct StorageBudget {
    limit: u64,
    used: u64,
}
impl StorageBudget {
    fn new(limit: u64, used: u64) -> Result<Self> {
        if used > limit {
            bail!("storage limit exceeded")
        }
        Ok(Self { limit, used })
    }
    fn commit(&mut self, bytes: u64) -> Result<()> {
        self.used = self
            .used
            .checked_add(bytes)
            .filter(|used| *used <= self.limit)
            .ok_or(StorageLimitExceeded)?;
        Ok(())
    }
}

struct BudgetWriter<'a, W> {
    writer: W,
    budget: &'a mut StorageBudget,
}
impl<'a, W: Write> Write for BudgetWriter<'a, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.budget
            .commit(bytes.len() as u64)
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.writer.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

fn storage_limit_bytes(storage_mb: u32) -> Result<u64> {
    u64::from(storage_mb)
        .checked_mul(1024 * 1024)
        .context("storage limit overflow")
}
fn is_storage_limit_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<StorageLimitExceeded>().is_some()
}

mod capture;
mod cli;
mod driver;
mod evidence;
mod harbor;
mod receipt;
mod sandbox;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use cli::ledger_outcome;
pub(crate) use cli::{execute_stdio_with, finalize_and_project, ledger_registration};
pub(crate) use harbor::{
    canonical_agent_allowed_hosts_digest, canonical_agent_kwargs_digest, canonical_task_set_digest,
    harbor_reliability_is_runtime, ingest_harbor_files, validate_sorted_unique_harbor_hosts,
    HarborIngestOptions,
};
pub(crate) use receipt::CanonicalTaskReceipt;
use receipt::{
    is_lower_snake_token, normalized_failure_fields, validate_content_ref, GraderReceipt,
    ReceiptFailure,
};

#[cfg(test)]
use capture::{base64_encode, write_transcript};
use capture::{
    diagnostic, elapsed_ms, read_stdin_bounded, receive_capture, spawn_capture,
    transcript_reference, wait_bounded, write_transcript_bounded, WaitStopReason,
};
use driver::{execute_request, resolve_existing_declared_path};
use evidence::{
    failure_result, input_snapshot_digest, refusal_result, refuse_ambient_credentials,
    requested_model, sha256_file, snapshot_result_evidence, validate_result_files,
    verify_declared_digest, workspace_size, FailureExecution,
};
use sandbox::{
    build_command, ensure_no_symlink_path, prepare_isolated_environment, sandbox_available,
    snapshot_executable, InvocationArtifacts,
};
#[cfg(test)]
use sandbox::{cleanup_invocation_artifacts, sandbox_profile};
