use super::*;

#[test]
fn response_model_migration_preserves_rows_indexes_and_triggers() {
    let root = temp_dir("response-model-preservation");
    let db = root.join("runs.sqlite");
    seed_response_model_legacy_db(&db, false);
    {
        let legacy = Connection::open(&db).expect("inspect legacy response-model schema");
        let (not_null, default_value): (i64, Option<String>) = legacy
            .query_row(
                "SELECT \"notnull\", dflt_value FROM pragma_table_info('run_records')
                     WHERE name = 'response_model'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read historical response-model definition");
        assert_eq!(not_null, 1);
        assert_eq!(default_value.as_deref(), Some("''"));
    }
    let conn = open_initialized(&db).expect("migrate response-model schema");
    let row_count: i64 = conn
        .query_row("SELECT count(*) FROM run_records", [], |row| row.get(0))
        .expect("count migrated run rows");
    assert_eq!(row_count, 2, "migration preserves every legacy row");
    let stored_empty: Option<String> = conn
        .query_row(
            "SELECT response_model FROM run_records WHERE run_id = 'run-legacy'",
            [],
            |row| row.get(0),
        )
        .expect("read migrated empty response model");
    assert_eq!(
        stored_empty, None,
        "legacy empty response model becomes NULL"
    );
    let stored_nonempty: Option<String> = conn
        .query_row(
            "SELECT response_model FROM run_records WHERE run_id = 'run-legacy-preserved'",
            [],
            |row| row.get(0),
        )
        .expect("read preserved response model");
    assert_eq!(stored_nonempty.as_deref(), Some("provider/model"));
    let index_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'explicit_run_records_benchmark'",
                [],
                |row| row.get(0),
            )
            .expect("query preserved index");
    assert_eq!(index_count, 1);
    let trigger_count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'explicit_run_records_audit'",
                [],
                |row| row.get(0),
            )
            .expect("query preserved trigger");
    assert_eq!(trigger_count, 1);
    conn.execute(
        "UPDATE run_records SET response_model = 'provider/model' WHERE run_id = 'run-legacy'",
        [],
    )
    .expect("exercise preserved trigger");
    let audit_count: i64 = conn
        .query_row("SELECT count(*) FROM run_record_audit", [], |row| {
            row.get(0)
        })
        .expect("read trigger audit");
    assert_eq!(audit_count, 1);
}

#[test]
fn harbor_reliability_migration_excludes_legacy_rows_from_denominators() {
    let root = temp_dir("harbor-reliability-migration");
    let db = root.join("runs.sqlite");
    seed_response_model_legacy_db(&db, false);
    let conn = Connection::open(&db).expect("open legacy Harbor ledger");
    conn.execute_batch(
            "CREATE TABLE harbor_task_results (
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
                reliability_failure_json TEXT,
                evidence_json TEXT NOT NULL,
                PRIMARY KEY (run_id, task_id)
            );
            INSERT INTO harbor_task_results(
                run_id, task_id, passed, reward, reward_breakdown_json,
                agent_name, harbor_task_ref, artifacts_json,
                reliability_failure_json, evidence_json
            ) VALUES
                ('run-legacy', 'reliability', 0, 0.0, '{}', 'agent', 'reliability', '[]', '{\"code\":\"timeout\"}', '{}'),
                ('run-legacy', 'quality', 1, 1.0, '{}', 'agent', 'quality', '[]', NULL, '{}');",
        )
        .expect("seed legacy Harbor rows");
    drop(conn);

    let conn = open_initialized(&db).expect("migrate Harbor reliability schema");
    let migrated: (i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT quality_eligible FROM harbor_task_results WHERE task_id = 'reliability'),
                    (SELECT quality_eligible FROM harbor_task_results WHERE task_id = 'quality')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated Harbor eligibility");
    assert_eq!(migrated, (0, 1));
}

#[test]
fn response_model_migration_refuses_extra_columns_without_mutation() {
    let root = temp_dir("response-model-extra-column");
    let db = root.join("runs.sqlite");
    seed_response_model_legacy_db(&db, true);
    let error = open_initialized(&db).expect_err("extra legacy column must be refused");
    assert!(
        error.to_string().contains("unrecognized column"),
        "{error:#}"
    );
    let conn = Connection::open(&db).expect("reopen refused ledger");
    let schema_meta_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta'",
            [],
            |row| row.get(0),
        )
        .expect("query refusal mutation");
    assert_eq!(
        schema_meta_count, 0,
        "refusal occurs before schema creation"
    );
    let extra_value: Option<String> = conn
        .query_row(
            "SELECT legacy_extra FROM run_records WHERE run_id = 'run-legacy'",
            [],
            |row| row.get(0),
        )
        .expect("read untouched legacy table");
    assert_eq!(extra_value, None);
    let response_not_null: i64 = conn
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('run_records') WHERE name = 'response_model'",
                [],
                |row| row.get(0),
            )
            .expect("read untouched response schema");
    assert_eq!(response_not_null, 1);
}

#[test]
fn opening_a_ledger_adds_prompt_quality_columns_with_historical_true_default() {
    let root = temp_dir("prompt-quality-migration");
    let db = root.join("runs.sqlite");
    {
        let conn = Connection::open(&db).expect("open pre-migration ledger");
        conn.execute_batch(
            "CREATE TABLE prompt_task_results (
                    run_id TEXT NOT NULL,
                    task_id TEXT NOT NULL,
                    passed INTEGER NOT NULL,
                    latency_ms INTEGER,
                    response_id TEXT,
                    requested_model TEXT,
                    response_model TEXT,
                    prompt_hash TEXT,
                    rubric_hash TEXT,
                    tracked_results_json TEXT NOT NULL DEFAULT '[]',
                    prompt_tokens INTEGER,
                    completion_tokens INTEGER,
                    total_tokens INTEGER,
                    cost_usd REAL,
                    output_text TEXT,
                    evidence_json TEXT NOT NULL,
                    PRIMARY KEY (run_id, task_id)
                );",
        )
        .expect("create pre-metric prompt task table");
        conn.execute(
            "INSERT INTO prompt_task_results (run_id, task_id, passed, evidence_json)
                 VALUES ('legacy-run', 'legacy-task', 1, '{}')",
            [],
        )
        .expect("insert pre-migration prompt task");
    }

    let conn = open_initialized(&db).expect("migrate ledger");
    let mut stmt = conn
        .prepare("PRAGMA table_info(prompt_task_results)")
        .expect("prepare schema query");
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(1))
        .expect("query columns")
        .collect::<std::result::Result<_, _>>()
        .expect("read columns");
    assert!(columns.iter().any(|column| column == "pass_metric"));
    assert!(columns.iter().any(|column| column == "pass_k"));
    assert!(columns.iter().any(|column| column == "quality_eligible"));
    let quality_eligible: i64 = conn
        .query_row(
            "SELECT quality_eligible FROM prompt_task_results
                 WHERE run_id = 'legacy-run' AND task_id = 'legacy-task'",
            [],
            |row| row.get(0),
        )
        .expect("read migrated prompt eligibility");
    assert_eq!(quality_eligible, 1);
}

#[test]
fn reopening_ledger_backfills_legacy_agentic_unknown_prompt_rows() {
    let root = temp_dir("prompt-unknown-migration");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report(&root, "test/judge-model", true);
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(evidence_path).expect("read agentic evidence"),
    )
    .expect("agentic evidence is JSON");
    evidence["tasks"][0]["verdict"] = serde_json::json!("unknown");
    evidence["tasks"][0]["passed"] = serde_json::json!(false);
    std::fs::write(evidence_path, serde_json::to_string(&evidence).unwrap())
        .expect("rewrite agentic UNKNOWN evidence");
    persist_report(&db, &report).expect("persist agentic UNKNOWN report");

    let legacy = Connection::open(&db).expect("open persisted ledger");
    legacy
        .execute("UPDATE prompt_task_results SET quality_eligible = 1", [])
        .expect("simulate legacy default eligibility");
    drop(legacy);

    let conn = open_initialized(&db).expect("reopen migrated ledger");
    let quality_eligible: i64 = conn
        .query_row(
            "SELECT quality_eligible FROM prompt_task_results",
            [],
            |row| row.get(0),
        )
        .expect("read migrated UNKNOWN eligibility");
    assert_eq!(quality_eligible, 0);
}
