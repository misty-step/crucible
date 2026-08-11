//! Run-store connection initialization and forward-only schema migrations.

use super::*;

/// How long a connection blocks-and-retries on `SQLITE_BUSY` before giving up,
/// rather than failing the instant a concurrent reader/writer holds the lock.
/// Every runner invocation, `crucible runs` query, and `serve` request opens
/// its own short-lived [`Connection`] against the same on-disk file (see
/// [`open_initialized`]), so concurrent access is routine, not exceptional,
/// once `serve`'s accept loop stops serializing requests.
pub(super) const RUN_LEDGER_BUSY_TIMEOUT_MS: u64 = 5_000;

pub(crate) fn open_initialized(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating run database directory {}", parent.display()))?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening run database {}", db_path.display()))?;
    // Explicit, not relying on rusqlite's own internal default: self-documents
    // the contention-tolerance contract here and survives a future rusqlite
    // upgrade that might change (or drop) its implicit default.
    conn.busy_timeout(std::time::Duration::from_millis(RUN_LEDGER_BUSY_TIMEOUT_MS))
        .context("setting sqlite busy_timeout")?;
    init_schema(&conn)?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    validate_legacy_run_records_schema(conn)?;
    let run_records_sql = run_records_create_table_sql("run_records", true);

    conn.execute_batch(&format!(
        "
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS schema_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        INSERT OR IGNORE INTO schema_meta (key, value)
        VALUES ('schema_version', 'crucible.run_store.v1');

        CREATE TABLE IF NOT EXISTS invocations (
            invocation_id TEXT PRIMARY KEY,
            created_at_unix_ms INTEGER NOT NULL,
            output_dir TEXT NOT NULL,
            run_report_path TEXT NOT NULL,
            report_schema_version TEXT NOT NULL,
            report_json TEXT NOT NULL
        );

        {run_records_sql}

        CREATE INDEX IF NOT EXISTS idx_run_records_benchmark
            ON run_records(benchmark_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_run_records_config
            ON run_records(benchmark_id, config_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_run_records_model
            ON run_records(benchmark_id, model, created_at_unix_ms DESC);

        CREATE TABLE IF NOT EXISTS run_artifacts (
            run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
            path TEXT NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (run_id, path)
        );

        CREATE TABLE IF NOT EXISTS prompt_task_results (
            run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
            task_id TEXT NOT NULL,
            task_class TEXT,
            passed INTEGER NOT NULL,
            quality_eligible INTEGER NOT NULL DEFAULT 1,
            latency_ms INTEGER,
            response_id TEXT,
            requested_model TEXT,
            response_model TEXT,
            prompt_hash TEXT,
            rubric_hash TEXT,
            pass_metric TEXT,
            pass_k INTEGER,
            tracked_results_json TEXT NOT NULL DEFAULT '[]',
            prompt_tokens INTEGER,
            completion_tokens INTEGER,
            total_tokens INTEGER,
            cost_usd REAL,
            output_text TEXT,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (run_id, task_id)
        );


        CREATE TABLE IF NOT EXISTS harbor_task_results (
            run_id TEXT NOT NULL REFERENCES run_records(run_id) ON DELETE CASCADE,
            task_id TEXT NOT NULL,
            task_digest TEXT,
            comparison_task_digest TEXT,
            passed INTEGER NOT NULL,
            reward REAL NOT NULL,
            reward_breakdown_json TEXT NOT NULL,
            agent_name TEXT NOT NULL,
            harbor_task_ref TEXT NOT NULL,
            latency_ms INTEGER,
            verifier_summary TEXT,
            artifacts_json TEXT NOT NULL,
            quality_eligible INTEGER NOT NULL DEFAULT 1,
            reliability_failure_json TEXT,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (run_id, task_id)
        );

        CREATE TABLE IF NOT EXISTS run_record_materializations (
            run_id TEXT PRIMARY KEY REFERENCES run_records(run_id) ON DELETE CASCADE,
            run_record_schema_version TEXT NOT NULL,
            run_record_json TEXT NOT NULL,
            evaluation_card_schema_version TEXT NOT NULL,
            evaluation_card_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS judge_licences (
            licence_key TEXT PRIMARY KEY,
            judge_model TEXT NOT NULL,
            unlocked INTEGER NOT NULL,
            n INTEGER NOT NULL,
            agreement REAL NOT NULL,
            cohen_kappa REAL NOT NULL,
            false_positive_rate REAL NOT NULL,
            false_negative_rate REAL NOT NULL,
            unlock_threshold REAL NOT NULL,
            self_evaluation_bias_risk INTEGER NOT NULL,
            generator_id TEXT,
            run_id TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL,
            calibration_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS runner_exchange_records (
            record_id INTEGER PRIMARY KEY AUTOINCREMENT,
            invocation_id TEXT NOT NULL,
            exchange_id TEXT NOT NULL,
            task_id TEXT NOT NULL,
            repo TEXT NOT NULL,
            git_sha TEXT NOT NULL,
            adapter_name TEXT NOT NULL,
            adapter_version TEXT NOT NULL,
            adapter_digest TEXT NOT NULL,
            candidate_kind TEXT NOT NULL,
            harness TEXT NOT NULL,
            harness_version TEXT NOT NULL,
            composition_requested TEXT,
            effort_requested TEXT,
            agent_kwargs_digest TEXT,
            agent_kwargs_base_digest TEXT,
            agent_allowed_hosts_digest TEXT,
            cell_id TEXT,
            cell_run_id TEXT,
            comparison_task_digest TEXT,
            task_set_digest TEXT,
            task_set_size INTEGER,
            retry_policy_digest TEXT,
            model_provider TEXT,
            model_name TEXT,
            status TEXT NOT NULL,
            error_code TEXT,
            retryable INTEGER,
            started_at TEXT NOT NULL,
            finished_at TEXT NOT NULL,
            request_json TEXT NOT NULL,
            result_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_invocation
            ON runner_exchange_records(invocation_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_exchange
            ON runner_exchange_records(exchange_id, created_at_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_runner_exchange_task_status
            ON runner_exchange_records(task_id, status, created_at_unix_ms DESC);
        CREATE TABLE IF NOT EXISTS harness_census_receipts (
            crucible_run_id TEXT PRIMARY KEY,
            trial_id TEXT NOT NULL UNIQUE,
            campaign_id TEXT NOT NULL,
            cell_id TEXT,
            cell_run_id TEXT,
            task_id TEXT,
            task_digest TEXT,
            comparison_task_digest TEXT,
            task_set_digest TEXT,
            task_set_size INTEGER,
            retry_policy_digest TEXT,
            agent_kwargs_base_digest TEXT,
            exchange_record_id INTEGER NOT NULL REFERENCES runner_exchange_records(record_id),
            request_ref TEXT NOT NULL,
            result_ref TEXT NOT NULL,
            receipt_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_census_receipts_campaign
            ON harness_census_receipts(campaign_id, created_at_unix_ms DESC);
        CREATE TABLE IF NOT EXISTS harness_census_comparisons (
            comparison_id TEXT PRIMARY KEY,
            campaign_id TEXT NOT NULL,
            cohort_id TEXT,
            task_set_digest TEXT,
            attribution TEXT NOT NULL,
            scope TEXT NOT NULL,
            comparison_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL
        );
        ",
    ))
    .context("initializing run-store schema")?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "composition_requested",
        "TEXT",
    )?;
    ensure_column(conn, "runner_exchange_records", "effort_requested", "TEXT")?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "agent_kwargs_digest",
        "TEXT",
    )?;
    ensure_column(
        conn,
        "runner_exchange_records",
        "agent_allowed_hosts_digest",
        "TEXT",
    )?;
    ensure_column(conn, "prompt_task_results", "task_class", "TEXT")?;
    ensure_column(
        conn,
        "prompt_task_results",
        "quality_eligible",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    conn.execute(
        "UPDATE prompt_task_results
         SET quality_eligible = 0
         WHERE quality_eligible = 1
           AND json_extract(evidence_json, '$.verdict') = 'unknown'
           AND run_id IN (
               SELECT run_id FROM run_records WHERE runner_kind = 'agentic_judge'
           )",
        [],
    )
    .context("backfilling agentic UNKNOWN prompt denominator eligibility")?;
    ensure_column(conn, "prompt_task_results", "latency_ms", "INTEGER")?;
    ensure_column(conn, "prompt_task_results", "response_id", "TEXT")?;
    ensure_column(conn, "prompt_task_results", "pass_metric", "TEXT")?;
    ensure_column(conn, "prompt_task_results", "pass_k", "INTEGER")?;
    ensure_column(
        conn,
        "prompt_task_results",
        "tracked_results_json",
        "TEXT NOT NULL DEFAULT '[]'",
    )?;
    ensure_column(
        conn,
        "harbor_task_results",
        "quality_eligible",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    ensure_column(
        conn,
        "harbor_task_results",
        "reliability_failure_json",
        "TEXT",
    )?;
    conn.execute(
        "UPDATE harbor_task_results
         SET quality_eligible = 0
         WHERE reliability_failure_json IS NOT NULL",
        [],
    )
    .context("backfilling Harbor reliability denominator eligibility")?;
    ensure_run_record_column(conn, "harness")?;
    ensure_run_record_column(conn, "tool_allowlist")?;
    ensure_run_record_column(conn, "trace_path")?;
    // Backlog 971: `DEFAULT 1` so every run in a ledger that predates the
    // calibration gate reads as trusted (not retroactively distrusted); new
    // rows always supply an explicit value computed from the run's own
    // evidence (see `EvidenceMetadata::trusted`), so the default only ever
    // back-fills historical rows.
    ensure_run_record_column(conn, "trusted")?;
    // Response identity is nullable. Reopening a legacy ledger normalizes
    // its empty-string sentinel to SQL NULL below.
    ensure_run_record_column(conn, "response_model")?;
    // Backlog 974: the grader/scoring identity already folded into
    // `config_id`, carried as its own column so `compare_configs` can test
    // axis equality directly instead of parsing `config_id`.
    ensure_run_record_column(conn, "scoring_id")?;
    // Backlog 974: an env-backed (`harbor_task`) run's declared
    // `ResourceEnvelope`, as raw JSON. `NULL` means undeclared or
    // not applicable; envelope presence is meaningful to comparison.
    ensure_run_record_column(conn, "resource_envelope")?;
    // Factory-fleet ff-s1: per-run git provenance, captured from the spec
    // file's containing directory at persist time. `NULL` for a built-in
    // receipt run, a spec outside any git checkout, or an older ledger that
    // predates this field; metadata only, never folded into config identity.
    ensure_run_record_column(conn, "git_sha")?;
    ensure_run_record_column(conn, "repo")?;
    for column in [
        "cell_id",
        "cell_run_id",
        "stage_manifest_digest",
        "task_set_digest",
        "comparison_task_digest",
        "task_set_size",
        "retry_policy_digest",
        "agent_kwargs_base_digest",
        "cell_status",
    ] {
        ensure_run_record_column(conn, column)?;
    }
    for (table, column, declaration) in [
        ("harness_census_receipts", "cell_id", "TEXT"),
        ("harness_census_receipts", "cell_run_id", "TEXT"),
        ("harness_census_receipts", "task_id", "TEXT"),
        ("harness_census_receipts", "task_digest", "TEXT"),
        (
            "runner_exchange_records",
            "agent_kwargs_base_digest",
            "TEXT",
        ),
        ("runner_exchange_records", "cell_id", "TEXT"),
        ("runner_exchange_records", "cell_run_id", "TEXT"),
        ("runner_exchange_records", "task_set_digest", "TEXT"),
        ("runner_exchange_records", "task_set_size", "INTEGER"),
        ("runner_exchange_records", "retry_policy_digest", "TEXT"),
        ("runner_exchange_records", "comparison_task_digest", "TEXT"),
        ("harness_census_receipts", "task_set_digest", "TEXT"),
        ("harness_census_receipts", "comparison_task_digest", "TEXT"),
        ("harness_census_receipts", "task_set_size", "INTEGER"),
        ("harness_census_receipts", "retry_policy_digest", "TEXT"),
        (
            "harness_census_receipts",
            "agent_kwargs_base_digest",
            "TEXT",
        ),
    ] {
        ensure_column(conn, table, column, declaration)?;
    }
    ensure_column(conn, "harbor_task_results", "task_digest", "TEXT")?;
    ensure_column(
        conn,
        "harbor_task_results",
        "comparison_task_digest",
        "TEXT",
    )?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_census_cell_task\n             ON harness_census_receipts(cell_run_id, task_id);\n         CREATE INDEX IF NOT EXISTS idx_census_cell_run\n             ON harness_census_receipts(cell_run_id, created_at_unix_ms DESC);\n         CREATE UNIQUE INDEX IF NOT EXISTS idx_harbor_cell_task\n             ON harbor_task_results(run_id, task_id);"
    )?;
    ensure_nullable_response_model(conn)?;
    census::ensure_census_receipts_without_run_fk(conn)?;
    ledger::init_schema(conn)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemaColumn {
    name: String,
    decl_type: String,
    not_null: i64,
    default_value: Option<String>,
    primary_key: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunRecordColumn {
    name: &'static str,
    decl_type: &'static str,
    not_null: i64,
    default_value: Option<&'static str>,
    primary_key: i64,
    references: Option<&'static str>,
}

const fn run_record_column(
    name: &'static str,
    decl_type: &'static str,
    not_null: i64,
    default_value: Option<&'static str>,
    primary_key: i64,
    references: Option<&'static str>,
) -> RunRecordColumn {
    RunRecordColumn {
        name,
        decl_type,
        not_null,
        default_value,
        primary_key,
        references,
    }
}

const RUN_RECORD_TABLE_SCHEMA: &[RunRecordColumn] = &[
    run_record_column("run_id", "TEXT", 0, None, 1, None),
    run_record_column(
        "invocation_id",
        "TEXT",
        1,
        None,
        0,
        Some("REFERENCES invocations(invocation_id) ON DELETE CASCADE"),
    ),
    run_record_column("ordinal", "INTEGER", 1, None, 0, None),
    run_record_column("benchmark_id", "TEXT", 1, None, 0, None),
    run_record_column("title", "TEXT", 1, None, 0, None),
    run_record_column("runner_kind", "TEXT", 1, None, 0, None),
    run_record_column("config_id", "TEXT", 1, None, 0, None),
    run_record_column("provider", "TEXT", 0, None, 0, None),
    run_record_column("model", "TEXT", 0, None, 0, None),
    run_record_column("created_at_unix_ms", "INTEGER", 1, None, 0, None),
    run_record_column("output_dir", "TEXT", 1, None, 0, None),
    run_record_column("run_report_path", "TEXT", 1, None, 0, None),
    run_record_column("evidence_path", "TEXT", 0, None, 0, None),
    run_record_column("spec_path", "TEXT", 0, None, 0, None),
    run_record_column("score_metric", "TEXT", 1, None, 0, None),
    run_record_column("successes", "INTEGER", 1, None, 0, None),
    run_record_column("n", "INTEGER", 1, None, 0, None),
    run_record_column("point", "REAL", 0, None, 0, None),
    run_record_column("lower", "REAL", 1, None, 0, None),
    run_record_column("upper", "REAL", 1, None, 0, None),
    run_record_column("confidence", "REAL", 1, None, 0, None),
    run_record_column("score_method", "TEXT", 1, None, 0, None),
    run_record_column("eval_json", "TEXT", 1, None, 0, None),
    run_record_column("harness", "TEXT", 0, None, 0, None),
    run_record_column("tool_allowlist", "TEXT", 0, None, 0, None),
    run_record_column("trace_path", "TEXT", 0, None, 0, None),
    run_record_column("trusted", "INTEGER", 1, Some("1"), 0, None),
    run_record_column("response_model", "TEXT", 0, None, 0, None),
    run_record_column("scoring_id", "TEXT", 1, Some("''"), 0, None),
    run_record_column("resource_envelope", "TEXT", 0, None, 0, None),
    run_record_column("git_sha", "TEXT", 0, None, 0, None),
    run_record_column("repo", "TEXT", 0, None, 0, None),
    run_record_column("cell_id", "TEXT", 0, None, 0, None),
    run_record_column("cell_run_id", "TEXT", 0, None, 0, None),
    run_record_column("stage_manifest_digest", "TEXT", 0, None, 0, None),
    run_record_column("task_set_digest", "TEXT", 0, None, 0, None),
    run_record_column("comparison_task_digest", "TEXT", 0, None, 0, None),
    run_record_column("task_set_size", "INTEGER", 0, None, 0, None),
    run_record_column("retry_policy_digest", "TEXT", 0, None, 0, None),
    run_record_column("agent_kwargs_base_digest", "TEXT", 0, None, 0, None),
    run_record_column("cell_status", "TEXT", 0, None, 0, None),
];

fn run_record_column_sql(column: &RunRecordColumn, include_name: bool) -> String {
    let mut declaration = if include_name {
        format!("{} {}", column.name, column.decl_type)
    } else {
        column.decl_type.to_string()
    };
    if column.primary_key != 0 {
        declaration.push_str(" PRIMARY KEY");
    }
    if column.not_null != 0 {
        declaration.push_str(" NOT NULL");
    }
    if let Some(default_value) = column.default_value {
        declaration.push_str(" DEFAULT ");
        declaration.push_str(default_value);
    }
    if let Some(references) = column.references {
        declaration.push(' ');
        declaration.push_str(references);
    }
    declaration
}

fn run_records_create_table_sql(table: &str, if_not_exists: bool) -> String {
    let create_clause = if if_not_exists { "IF NOT EXISTS " } else { "" };
    let columns = RUN_RECORD_TABLE_SCHEMA
        .iter()
        .map(|column| run_record_column_sql(column, true))
        .collect::<Vec<_>>()
        .join(",\n    ");
    format!("CREATE TABLE {create_clause}{table} (\n    {columns}\n);")
}

fn read_schema_columns(conn: &Connection, table: &str) -> Result<Vec<SchemaColumn>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("preparing {table} schema inspection"))?;
    let rows = statement.query_map([], |row| {
        Ok(SchemaColumn {
            name: row.get(1)?,
            decl_type: row.get(2)?,
            not_null: row.get(3)?,
            default_value: row.get(4)?,
            primary_key: row.get(5)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("reading {table} schema"))
}

fn expected_run_record_column(name: &str) -> Option<&'static RunRecordColumn> {
    RUN_RECORD_TABLE_SCHEMA
        .iter()
        .find(|expected| expected.name == name)
}
fn ensure_run_record_column(conn: &Connection, column: &str) -> Result<()> {
    let expected = expected_run_record_column(column)
        .with_context(|| format!("unknown run_records column {column:?}"))?;
    let declaration = run_record_column_sql(expected, false);
    ensure_column(conn, "run_records", column, &declaration)
}

fn validate_run_record_schema(columns: &[SchemaColumn], allow_missing: bool) -> Result<()> {
    for column in columns {
        let Some(expected) = expected_run_record_column(&column.name) else {
            anyhow::bail!(
                "run_records response_model migration refused: unrecognized column {:?}",
                column.name
            );
        };
        let matches_canonical = column.decl_type.eq_ignore_ascii_case(expected.decl_type)
            && column.not_null == expected.not_null
            && column.default_value.as_deref() == expected.default_value
            && column.primary_key == expected.primary_key;
        let matches_historical_response_model = column.name == "response_model"
            && column.decl_type.eq_ignore_ascii_case("TEXT")
            && column.not_null == 1
            && matches!(column.default_value.as_deref(), None | Some("''"))
            && column.primary_key == 0;
        if !matches_canonical && !matches_historical_response_model {
            anyhow::bail!(
                "run_records response_model migration refused: unsupported schema for {:?}",
                column.name
            );
        }
    }
    if !allow_missing {
        for expected in RUN_RECORD_TABLE_SCHEMA {
            if !columns.iter().any(|column| column.name == expected.name) {
                anyhow::bail!(
                    "run_records response_model migration refused: missing column {:?}",
                    expected.name
                );
            }
        }
    }
    Ok(())
}

/// Reject an untrusted legacy shape before additive `ALTER TABLE` operations
/// can mutate it. Missing known columns remain valid additive migrations.
fn validate_legacy_run_records_schema(conn: &Connection) -> Result<()> {
    let columns = read_schema_columns(conn, "run_records")?;
    validate_run_record_schema(&columns, true)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl_type: &str) -> Result<()> {
    let columns = read_schema_columns(conn, table)?;
    if !columns.iter().any(|existing| existing.name == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl_type}"),
            [],
        )
        .with_context(|| format!("adding {table}.{column} column"))?;
    }
    Ok(())
}

fn ensure_nullable_response_model(conn: &Connection) -> Result<()> {
    let columns = read_schema_columns(conn, "run_records")?;
    validate_run_record_schema(&columns, false)?;
    let response_model_not_null = columns
        .iter()
        .find(|column| column.name == "response_model")
        .map(|column| column.not_null);
    if response_model_not_null != Some(1) {
        conn.execute(
            "UPDATE run_records SET response_model = NULL WHERE response_model = ''",
            [],
        )
        .context("normalizing empty response models")?;
        return Ok(());
    }

    let index_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = 'run_records' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let trigger_sql = {
        let mut statement = conn.prepare(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'trigger' AND tbl_name = 'run_records' AND sql IS NOT NULL",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    let legacy_alter_table: i64 =
        conn.query_row("PRAGMA legacy_alter_table", [], |row| row.get(0))?;
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    }
    conn.execute_batch("PRAGMA legacy_alter_table = ON")?;
    let migration = (|| -> Result<()> {
        let run_records_sql = run_records_create_table_sql("run_records", false);
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             ALTER TABLE run_records RENAME TO run_records_response_model_old;
             {run_records_sql}
             INSERT INTO run_records (
                 run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                 config_id, provider, model, created_at_unix_ms, output_dir,
                 run_report_path, evidence_path, spec_path, score_metric, successes,
                 n, point, lower, upper, confidence, score_method, eval_json,
                 harness, tool_allowlist, trace_path, trusted, response_model,
                 scoring_id, resource_envelope, git_sha, repo
             ) SELECT
                 run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                 config_id, provider, model, created_at_unix_ms, output_dir,
                 run_report_path, evidence_path, spec_path, score_metric, successes,
                 n, point, lower, upper, confidence, score_method, eval_json,
                 harness, tool_allowlist, trace_path, trusted, response_model,
                 scoring_id, resource_envelope, git_sha, repo
             FROM run_records_response_model_old;
             DROP TABLE run_records_response_model_old;
             UPDATE run_records SET response_model = NULL WHERE response_model = '';"
        ))?;
        for sql in index_sql.iter().chain(trigger_sql.iter()) {
            conn.execute_batch(sql)?;
        }
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if migration.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.execute_batch(&format!("PRAGMA legacy_alter_table = {legacy_alter_table}"))?;
    if foreign_keys != 0 {
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
    }
    migration
}
