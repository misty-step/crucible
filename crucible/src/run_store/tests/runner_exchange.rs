use super::*;

#[test]
fn census_cell_run_id_collision_refuses_before_child_or_aggregate_mutation() {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runner-exchange-census");
    let root = temp_dir("census-run-id-collision");
    let db = root.join("runs.sqlite");
    let ordinary_run_id = "harness-census-v0--cell-001";
    {
        let conn = open_initialized(&db).expect("create collision ledger");
        conn.execute(
            "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES ('ordinary-invocation', 1, 'out', 'out/report.json', 'v1', '{}')",
            [],
        )
        .expect("seed ordinary invocation");
        conn.execute(
            "INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json,
                    harness, tool_allowlist, trace_path, trusted, response_model,
                    scoring_id, resource_envelope, git_sha, repo, cell_id, cell_run_id,
                    stage_manifest_digest, task_set_digest, comparison_task_digest,
                    task_set_size, retry_policy_digest, agent_kwargs_base_digest, cell_status
                ) VALUES (
                    ?1, 'ordinary-invocation', 0, 'ordinary-benchmark', 'ordinary run',
                    'prompt_benchmark', 'ordinary-config', NULL, NULL, 1, 'out',
                    'out/report.json', NULL, NULL, 'pass', 7, 8, 0.875, 0.0, 1.0,
                    0.95, 'wilson', '{}', NULL, NULL, NULL, 1, NULL, '', NULL, NULL,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
            params![ordinary_run_id],
        )
        .expect("seed ordinary run row");
    }
    type CollisionSnapshot = (
        i64,
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        Option<f64>,
    );
    let before: CollisionSnapshot = {
        let conn = Connection::open(&db).expect("open collision ledger before ingest");
        conn.query_row(
            "SELECT
                    (SELECT count(*) FROM invocations),
                    (SELECT count(*) FROM run_records),
                    (SELECT count(*) FROM runner_exchange_records),
                    (SELECT count(*) FROM harness_census_receipts),
                    (SELECT count(*) FROM harbor_task_results),
                    successes, n, point
                 FROM run_records WHERE run_id = ?1",
            params![ordinary_run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .expect("read collision ledger before ingest")
    };
    let options = crate::runner_exchange::HarborIngestOptions {
        root: source.clone(),
        ..Default::default()
    };
    let error = crate::runner_exchange::ingest_harbor_files(
        &source.join("request.json"),
        &source.join("result.json"),
        &source.join("trial.json"),
        Some(&source.join("grader.json")),
        &options,
        &db,
    )
    .expect_err("ordinary run ID collision must be refused");
    let message = format!("{error:#}");
    assert!(
        message.contains("collides with a different run identity"),
        "{message}"
    );
    let conn = Connection::open(&db).expect("open collision ledger after ingest");
    let after: CollisionSnapshot = conn
        .query_row(
            "SELECT
                    (SELECT count(*) FROM invocations),
                    (SELECT count(*) FROM run_records),
                    (SELECT count(*) FROM runner_exchange_records),
                    (SELECT count(*) FROM harness_census_receipts),
                    (SELECT count(*) FROM harbor_task_results),
                    successes, n, point
                 FROM run_records WHERE run_id = ?1",
            params![ordinary_run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .expect("read collision ledger after ingest");
    assert_eq!(after, before);
}

#[test]
fn harbor_receipt_config_id_separates_every_identity_axis() {
    let receipt = identity_receipt();
    let base = harbor_receipt_config_id(&receipt);
    let (prefix, payload) = base
        .split_once(":json=")
        .expect("structured Harbor identity");
    assert_eq!(prefix, "harbor:omp");
    let identity: BTreeMap<String, String> =
        serde_json::from_str(payload).expect("Harbor identity JSON");
    assert_eq!(identity["composition"], "compose-a");
    assert_eq!(identity["task_set_size"], "1");
    assert_eq!(identity["tool_manifest_digest"], "sha256:tools");
    for (name, variant) in [
        ("Harbor version", {
            let mut value = receipt.clone();
            value.harness_version = "17.2.12".to_string();
            value
        }),
        ("composition", {
            let mut value = receipt.clone();
            value.composition = "compose-b".to_string();
            value
        }),
        ("reasoning effort", {
            let mut value = receipt.clone();
            value.effort_requested = Some("high".to_string());
            value
        }),
        ("network mode", {
            let mut value = receipt.clone();
            value.network_mode = "private".to_string();
            value
        }),
        ("transport network mode", {
            let mut value = receipt.clone();
            value.transport_network_mode = "private".to_string();
            value
        }),
        ("network enforcement", {
            let mut value = receipt.clone();
            value.network_enforcement = "broker".to_string();
            value
        }),
        ("task network enforcement", {
            let mut value = receipt.clone();
            value.task_network_enforcement = "broker".to_string();
            value
        }),
        ("base agent kwargs", {
            let mut value = receipt.clone();
            value.agent_kwargs_base_digest = "sha256:kwargs-base-b".to_string();
            value
        }),
        ("allowed hosts", {
            let mut value = receipt.clone();
            value.agent_allowed_hosts_digest = "sha256:hosts-b".to_string();
            value
        }),
        ("tool manifest digest", {
            let mut value = receipt.clone();
            value.tool_manifest_digest = Some("sha256:tools-b".to_string());
            value
        }),
    ] {
        assert_ne!(
            base,
            harbor_receipt_config_id(&variant),
            "{name} must change the persisted config identity"
        );
    }
}

#[test]
fn census_migration_removes_legacy_reliability_rows_but_keeps_receipts() {
    let root = temp_dir("census-reliability-migration");
    let db = root.join("runs.sqlite");
    {
        let conn = open_initialized(&db).expect("create current ledger");
        conn.execute_batch(
                "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES
                    ('inv-quality', 1, 'out', 'out/quality.json', 'v1', '{}'),
                    ('inv-reliability', 2, 'out', 'out/reliability.json', 'v1', '{}');
                INSERT INTO runner_exchange_records (
                    invocation_id, exchange_id, task_id, repo, git_sha, adapter_name,
                    adapter_version, adapter_digest, candidate_kind, harness,
                    harness_version, composition_requested, effort_requested,
                    agent_kwargs_digest, agent_allowed_hosts_digest, model_provider,
                    model_name, status, error_code, retryable, started_at, finished_at,
                    request_json, result_json, created_at_unix_ms
                ) VALUES
                    ('inv-quality', 'exchange-quality', 'task-quality', 'repo', 'sha',
                     'adapter', '1', 'digest', 'agent', 'harbor', '1', NULL, NULL,
                     NULL, NULL, 'provider', 'model', 'success', NULL, NULL,
                     'start', 'finish', '{}', '{}', 1),
                    ('inv-reliability', 'exchange-reliability', 'task-reliability', 'repo', 'sha',
                     'adapter', '1', 'digest', 'agent', 'harbor', '1', NULL, NULL,
                     NULL, NULL, 'provider', 'model', 'refused', 'provider_error', 1,
                     'start', 'finish', '{}', '{}', 2);
                INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json,
                    harness, tool_allowlist, trace_path, trusted, response_model,
                    scoring_id, resource_envelope, git_sha, repo
                ) VALUES
                    ('quality-run', 'inv-quality', 0, 'census-bench', 'Quality', 'harbor_task',
                     'quality-config', 'provider', 'model', 1, 'out', 'out/quality.json',
                     NULL, NULL, 'hard_pass', 1, 1, 1.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                     'harbor', NULL, NULL, 1, NULL, '', NULL, NULL, NULL),
                    ('reliability-run', 'inv-reliability', 0, 'census-bench', 'Reliability', 'harbor_task',
                     'reliability-config', 'provider', 'model', 2, 'out', 'out/reliability.json',
                     NULL, NULL, 'hard_pass', 0, 1, 0.0, 0.0, 1.0, 0.95, 'wilson', '{}',
                     'harbor', NULL, NULL, 1, NULL, '', NULL, NULL, NULL);
                INSERT INTO harbor_task_results (
                    run_id, task_id, passed, reward, reward_breakdown_json, agent_name,
                    harbor_task_ref, latency_ms, verifier_summary, artifacts_json, evidence_json
                ) VALUES
                    ('quality-run', 'task-quality', 1, 1.0, '{}', 'harbor', 'task-quality',
                     NULL, NULL, '[]', '{}'),
                    ('reliability-run', 'task-reliability', 0, 0.0, '{}', 'harbor', 'task-reliability',
                     NULL, NULL, '[]', '{}');
                INSERT INTO harness_census_receipts (
                    crucible_run_id, trial_id, campaign_id, exchange_record_id,
                    request_ref, result_ref, receipt_json, created_at_unix_ms
                ) VALUES
                    ('quality-run', 'trial-quality', 'census-bench', 1, 'req-q', 'res-q',
                     '{\"trial_status\":\"quality_failure\"}', 1),
                    ('reliability-run', 'trial-reliability', 'census-bench', 2, 'req-r', 'res-r',
                     '{\"trial_status\":\"reliability_failure\"}', 2);
                PRAGMA foreign_keys = OFF;
                ALTER TABLE harness_census_receipts RENAME TO harness_census_receipts_legacy;
                CREATE TABLE harness_census_receipts (
                    crucible_run_id TEXT PRIMARY KEY REFERENCES run_records(run_id),
                    trial_id TEXT NOT NULL UNIQUE,
                    campaign_id TEXT NOT NULL,
                    exchange_record_id INTEGER NOT NULL REFERENCES runner_exchange_records(record_id),
                    request_ref TEXT NOT NULL,
                    result_ref TEXT NOT NULL,
                    receipt_json TEXT NOT NULL,
                    created_at_unix_ms INTEGER NOT NULL
                );
                INSERT INTO harness_census_receipts
                    (crucible_run_id, trial_id, campaign_id, exchange_record_id,
                     request_ref, result_ref, receipt_json, created_at_unix_ms)
                SELECT crucible_run_id, trial_id, campaign_id, exchange_record_id,
                    request_ref, result_ref, receipt_json, created_at_unix_ms
                FROM harness_census_receipts_legacy;
                DROP TABLE harness_census_receipts_legacy;",
            )
            .expect("seed legacy census receipt foreign key");
    }

    let conn = open_initialized(&db).expect("reopen and migrate census ledger");
    let counts: (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM run_records),
                        (SELECT count(*) FROM harbor_task_results),
                        (SELECT count(*) FROM harness_census_receipts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("count migrated census rows");
    assert_eq!(
        counts,
        (1, 1, 2),
        "quality rows survive and reliability rows are removed"
    );

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("census-bench"),
            ..Default::default()
        },
    )
    .expect("list migrated quality runs");
    assert_eq!(list.runs.len(), 2);
    assert!(list.runs.iter().any(|run| run.run_id == "quality-run"));
    let reliability = list
        .runs
        .iter()
        .find(|run| run.run_id == "reliability-run")
        .expect("receipt-only reliability run remains visible");
    assert_eq!(reliability.cell_status.as_deref(), Some("invalid"));
    assert_eq!(reliability.n, 0);

    let history = score_history(&db, "census-bench", "reliability-config")
        .expect("query reliability history");
    assert!(
        history.points.is_empty(),
        "reliability rows are absent from history"
    );
    assert_eq!(
        score_history(&db, "census-bench", "quality-config")
            .expect("query quality history")
            .points
            .len(),
        1
    );
    assert!(
        compare_configs(
            &db,
            "census-bench",
            "reliability-config",
            "quality-config",
            0.05,
            false,
        )
        .is_err(),
        "compare excludes the removed reliability score"
    );

    let detail = show_run(&db, "reliability-run").expect("show receipt-only reliability run");
    assert_eq!(detail.run.score_metric, "reliability_failure");
    assert!(detail.run_record.is_none());
    assert_eq!(detail.census_receipts.len(), 1);
    assert!(detail.harbor_tasks.is_empty());
}
