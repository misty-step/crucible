use std::path::PathBuf;

use clap::Subcommand;

use crate::run_store;

#[derive(Debug, Subcommand)]
pub(super) enum LedgerCommand {
    /// Import a sanitized terminal-attempt manifest.
    Import {
        #[arg(long, value_name = "PATH")]
        manifest: PathBuf,
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// List normalized attempts with stable filters.
    List(Box<LedgerListArgs>),
    /// Show one normalized attempt and all linked evidence.
    Show {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(value_name = "ATTEMPT_ID")]
        attempt_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Verify database integrity and referenced CAS bytes.
    Verify {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        artifacts: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Remove unreferenced CAS objects left by an interrupted ledger commit.
    RecoverOrphans {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        artifacts: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Create an immutable online SQLite backup and CAS snapshot.
    Backup {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        artifacts: PathBuf,
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Restore a verified backup into absent target paths.
    Restore {
        #[arg(long, value_name = "DIR")]
        backup: PathBuf,
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        artifacts: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Resolve and verify one content-addressed artifact.
    Artifact {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        artifacts: Option<PathBuf>,
        #[arg(value_name = "CAS_URI")]
        uri: String,
        #[arg(long)]
        json: bool,
    },
    /// Mark stale non-terminal attempts as lost.
    Reconcile {
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,
        #[arg(long, value_name = "RFC3339")]
        before: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, clap::Args)]
pub(super) struct LedgerListArgs {
    #[arg(long, value_name = "PATH")]
    db: Option<PathBuf>,
    #[arg(long, value_name = "ID")]
    eval: Option<String>,
    #[arg(long, value_name = "ID")]
    benchmark: Option<String>,
    #[arg(long, value_name = "ID")]
    task: Option<String>,
    #[arg(long, value_name = "TEXT")]
    model: Option<String>,
    #[arg(long, value_name = "TEXT")]
    observed_model: Option<String>,
    #[arg(long, value_name = "TEXT")]
    harness: Option<String>,
    #[arg(long, value_name = "TEXT")]
    observed_harness: Option<String>,
    #[arg(long, value_name = "TEXT")]
    composition: Option<String>,
    #[arg(long, value_name = "TEXT")]
    observed_composition: Option<String>,
    #[arg(long, value_name = "TEXT")]
    source: Option<String>,
    #[arg(long, value_name = "STATUS")]
    status: Option<String>,
    #[arg(long, value_name = "OUTCOME")]
    outcome: Option<String>,
    #[arg(long, value_name = "CLASS")]
    failure_class: Option<String>,
    #[arg(long, value_name = "STATUS")]
    judge_calibration_status: Option<String>,
    #[arg(long, value_name = "NUMBER")]
    min_score: Option<f64>,
    #[arg(long, value_name = "NUMBER")]
    max_score: Option<f64>,
    #[arg(long, value_name = "TEXT")]
    decision: Option<String>,
    #[arg(long, value_name = "USD")]
    min_cost_usd: Option<f64>,
    #[arg(long, value_name = "USD")]
    max_cost_usd: Option<f64>,
    #[arg(long, value_name = "REPOSITORY")]
    repo: Option<String>,
    #[arg(long, value_name = "REVISION")]
    revision: Option<String>,
    #[arg(long, value_name = "BOOL")]
    quality_eligible: Option<bool>,
    #[arg(long = "from", value_name = "RFC3339")]
    from: Option<String>,
    #[arg(long, value_name = "RFC3339")]
    until: Option<String>,
    #[arg(long, value_name = "N")]
    limit: Option<i64>,
    #[arg(long)]
    json: bool,
}

pub(super) fn run(command: LedgerCommand) -> anyhow::Result<()> {
    match command {
        LedgerCommand::Import {
            manifest,
            root,
            db,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::import_manifest(&db, &manifest, &root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "imported {} attempt(s), reused {}",
                    report.imported, report.reused
                );
                println!("database {}", report.db);
                if !report.missing_artifacts.is_empty() {
                    println!(
                        "missing optional artifacts {}",
                        report.missing_artifacts.len()
                    );
                }
            }
            Ok(())
        }
        LedgerCommand::List(options) => {
            let LedgerListArgs {
                db,
                eval,
                benchmark,
                task,
                model,
                observed_model,
                harness,
                observed_harness,
                composition,
                observed_composition,
                source,
                status,
                outcome,
                failure_class,
                judge_calibration_status,
                min_score,
                max_score,
                decision,
                min_cost_usd,
                max_cost_usd,
                repo,
                revision,
                quality_eligible,
                from,
                until,
                limit,
                json,
            } = *options;
            let db = db.unwrap_or_else(run_store::default_db_path);
            let filter = run_store::ledger::AttemptListFilter {
                eval_id: eval,
                benchmark_id: benchmark,
                task_id: task,
                model,
                observed_model,
                harness,
                observed_harness,
                composition,
                observed_composition,
                source,
                status,
                outcome,
                failure_class,
                judge_calibration_status,
                min_score,
                max_score,
                decision,
                min_cost_usd,
                max_cost_usd,
                source_repo: repo,
                source_revision: revision,
                quality_eligible,
                from_unix_ms: from
                    .as_deref()
                    .map(run_store::parse_timestamp_bound)
                    .transpose()?,
                until_unix_ms: until
                    .as_deref()
                    .map(run_store::parse_timestamp_bound)
                    .transpose()?,
                limit,
            };
            let report = run_store::ledger::list_attempts(&db, &filter)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for attempt in &report.attempts {
                    println!(
                        "{} {} {} {} {}",
                        attempt.attempt_id,
                        attempt.status,
                        attempt.outcome,
                        attempt.eval_id,
                        attempt.model.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
        LedgerCommand::Show {
            db,
            attempt_id,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::show_attempt(&db, &attempt_id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{} {} {}",
                    report.attempt.attempt_id, report.attempt.status, report.attempt.outcome
                );
                println!("definition {}", report.attempt.eval_id);
                println!("artifacts {}", report.artifacts.len());
            }
            Ok(())
        }
        LedgerCommand::Verify {
            db,
            artifacts,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::verify(&db, artifacts.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{}",
                    if report.ok {
                        "ledger verified"
                    } else {
                        "ledger verification failed"
                    }
                );
                println!("checked {} artifact(s)", report.checked_artifacts);
                println!("orphans {}", report.orphan_objects.len());
            }
            if report.ok {
                Ok(())
            } else {
                anyhow::bail!("ledger verification failed")
            }
        }
        LedgerCommand::RecoverOrphans {
            db,
            artifacts,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::recover_crash_orphans(&db, artifacts.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "removed {} crash-orphan object(s)",
                    report.removed_objects.len()
                );
                println!(
                    "retained {} referenced object(s)",
                    report.retained_objects.len()
                );
            }
            Ok(())
        }
        LedgerCommand::Backup {
            db,
            artifacts,
            out,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::backup(&db, &artifacts, &out)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("backup {}", report.backup);
                println!("database {}", report.database_sha256);
                println!("artifacts {}", report.artifacts);
            }
            Ok(())
        }
        LedgerCommand::Restore {
            backup,
            db,
            artifacts,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let report = run_store::ledger::restore(&backup, &db, &artifacts)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("restored {}", report.db);
                println!("attempts {}", report.attempts);
                println!("artifacts {}", report.artifacts);
            }
            Ok(())
        }
        LedgerCommand::Artifact {
            db,
            artifacts,
            uri,
            json,
        } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let artifacts = artifacts.unwrap_or_else(|| run_store::ledger::artifacts_root(&db));
            let path = run_store::ledger::resolve_artifact_uri(&db, &artifacts, &uri)?;
            let size_bytes = std::fs::metadata(&path)?.len();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema_version": "crucible.eval_ledger.v1",
                        "uri": uri,
                        "path": path,
                        "size_bytes": size_bytes,
                    }))?
                );
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        LedgerCommand::Reconcile { db, before, json } => {
            let db = db.unwrap_or_else(run_store::default_db_path);
            let cutoff_unix_ms = run_store::parse_timestamp_bound(&before)?;
            let reconciled = run_store::ledger::reconcile_stale_attempts(&db, cutoff_unix_ms)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema_version": "crucible.eval_ledger.v1",
                        "db": db,
                        "cutoff_unix_ms": cutoff_unix_ms,
                        "reconciled": reconciled,
                    }))?
                );
            } else {
                println!("reconciled {reconciled} stale attempt(s)");
            }
            Ok(())
        }
    }
}
