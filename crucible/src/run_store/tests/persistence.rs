use super::*;

#[test]
fn persists_prompt_run_rows_and_artifact_pointers() {
    let root = temp_dir("persist");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    let receipt = persist_report(&db, &report).expect("persist report");

    assert_eq!(receipt.run_records, 1);
    assert_eq!(receipt.prompt_task_results, 1);

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].benchmark_id, "prompt-smoke-v0");
    assert_eq!(list.runs[0].model.as_deref(), Some("test/model-a"));
    assert_eq!(list.runs[0].score_metric, "prompt_rubric_pass_rate");
    assert!(
        list.runs[0].config_id.contains("temp=0") && list.runs[0].config_id.contains("max=8"),
        "prompt config id preserves runner params: {}",
        list.runs[0].config_id
    );

    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    assert_eq!(detail.artifacts.len(), 2);
    assert_eq!(detail.prompt_tasks.len(), 1);
    assert_eq!(detail.prompt_tasks[0].task_id, "exact");
    assert_eq!(
        detail.prompt_tasks[0].class.as_deref(),
        Some("format_adherence")
    );
    assert_eq!(detail.prompt_tasks[0].input_units, Some(7));
    assert_eq!(
        detail.prompt_tasks[0].output_text.as_deref(),
        Some("crucible-smoke")
    );
    assert!(detail.prompt_tasks[0].tracked_results.is_empty());
    let card = detail
        .evaluation_card
        .as_ref()
        .expect("evaluation card is persisted");
    assert_eq!(card["schema_version"], "crucible.evaluation_card.v1");
    assert_eq!(card["provenance"]["model"], "test/model-a");
    assert_eq!(card["provenance"]["model_version"], "test/model-a");
    assert_eq!(card["provenance"]["temperature"], 0.0);
    assert_eq!(card["provenance"]["prompt_hash"], "fnv1a64:prompt");
    assert_eq!(card["provenance"]["rubric_hash"], "fnv1a64:rubric");
    assert!(
        card["provenance"].get("fixture_refs").is_none(),
        "fixtures are omitted when the spec declares none: {card}"
    );
    assert_eq!(card["cost_usd"], 0.0);
    assert!(
        card["timestamp"]
            .as_str()
            .expect("timestamp string")
            .ends_with('Z'),
        "timestamp is RFC3339 UTC: {card}"
    );

    let record = detail.run_record.as_ref().expect("run record is persisted");
    assert_eq!(record["schema_version"], "crucible.run_record.v1");
    assert_eq!(record["benchmark_id"], "prompt-smoke-v0");
    assert_eq!(record["score"]["metric"], "prompt_rubric_pass_rate");
    assert_eq!(record["evaluation_card"], *card);
}

#[test]
fn persists_a_normalized_success_with_score_identity_and_cas_artifacts() {
    let root = temp_dir("normalized-success");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    persist_report(&db, &report).expect("persist successful report");

    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list normalized attempts");
    assert_eq!(attempts.attempts.len(), 1);
    let attempt = &attempts.attempts[0];
    assert_eq!(attempt.status, "completed");
    assert_eq!(attempt.outcome, "pass");
    assert!(attempt.quality_eligible);
    assert_eq!(attempt.score, Some(1.0));
    assert_eq!(attempt.cost_usd, Some(0.0));
    let detail = ledger::show_attempt(&db, &attempt.attempt_id).expect("show normalized attempt");
    assert_eq!(detail.attempt.eval_id, "prompt-smoke-v0");
    assert_eq!(detail.attempt.model.as_deref(), Some("test/model-a"));
    assert_eq!(detail.record["terminal"]["score"]["successes"], 1);
    assert_eq!(detail.record["terminal"]["usage"]["input_tokens"], 7);
    assert_eq!(detail.record["terminal"]["usage"]["output_tokens"], 3);
    assert_eq!(detail.record["terminal"]["usage"]["latency_ms"], 42);
    assert!(
        detail.definition["spec"]["runner"]["corpus"]
            .get("config")
            .is_some(),
        "definition identity preserves treatment config"
    );
    assert_eq!(
        detail.definition["spec"]["runner"]["corpus"]["config"]["system_prompt"],
        "prompt-one"
    );
    assert_eq!(detail.artifacts.len(), 2);
    assert!(detail
        .artifacts
        .iter()
        .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
    assert!(detail.requested_treatment["config_id"].as_str().is_some());
}

#[test]
fn pre_registered_ordinary_attempt_is_reused_by_report_persistence() {
    let root = temp_dir("pre-registered-persistence");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    let spec_path = root.join("prompt-smoke-v0.json");
    let spec = crate::spec_run::load_spec(&spec_path).expect("load prompt fixture");
    let options = crate::spec_run::RunOptions::with_prompt_model("test/model-a");
    let registration = crate::spec_run::register_ordinary_attempt(&db, &spec, &spec_path, &options)
        .expect("register ordinary attempt")
        .expect("prompt registration");
    let terminal_outcome = typed_completed_outcome(&report.evals[0], true);
    let first = persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
        .expect("persist report using registration");
    let second = persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
        .expect("replay registered report");
    assert_eq!(first.invocation_id, second.invocation_id);
    let mut multi_eval = report.clone();
    multi_eval.evals.push(report.evals[0].clone());
    let error =
        persist_report_with_registration(&db, &multi_eval, &registration, &terminal_outcome)
            .expect_err("registered reports must be singleton");
    assert!(error.to_string().contains("exactly one eval"));
    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list normalized attempts");
    assert_eq!(attempts.attempts.len(), 1);
    assert_eq!(
        attempts.attempts[0].attempt_id,
        registration.identity.attempt_id
    );
    assert_eq!(attempts.attempts[0].status, "completed");
}

#[test]
fn registered_terminal_truth_ignores_changed_optional_report_metadata() {
    let baseline_root = temp_dir("typed-terminal-baseline");
    let changed_root = temp_dir("typed-terminal-changed");
    let db = baseline_root.join("runs.sqlite");
    let baseline = agentic_judge_report_with_calibration(
        &baseline_root,
        "test/judge-model",
        "typed-terminal-licence",
        true,
    );
    let changed = agentic_judge_report_with_calibration(
        &changed_root,
        "test/judge-model",
        "typed-terminal-licence",
        true,
    );
    let changed_evidence_path = Path::new(&changed.evals[0].artifacts[1]);
    let mut changed_evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(changed_evidence_path).expect("read changed judge evidence"),
    )
    .expect("parse changed judge evidence");
    changed_evidence["calibration"]["unlocked"] = Value::Bool(false);
    changed_evidence["calibration"]["agreement"] = serde_json::json!(0.0);
    std::fs::write(
        changed_evidence_path,
        serde_json::to_string_pretty(&changed_evidence).expect("serialize changed evidence"),
    )
    .expect("change optional calibration metadata after execution");

    let registration = |attempt_id: &str| AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: attempt_id.to_string(),
            idempotency_key: attempt_id.to_string(),
            source: "crucible.spec_run".to_string(),
            benchmark_id: "agentic-judge-smoke".to_string(),
            task_id: None,
        },
        definition: NormalizedDefinition {
            eval_id: "agentic-judge-smoke".to_string(),
            schema_version: Some("crucible.eval_spec.v1".to_string()),
            definition: serde_json::json!({"task": "agentic-judge-smoke"}),
            source_repo: None,
            source_revision: None,
        },
        treatment: RequestedTreatment {
            model_provider: Some("open_router".to_string()),
            model_name: Some("test/judge-model".to_string()),
            reasoning_effort: None,
            harness_name: None,
            harness_version: None,
            composition: None,
            requested: serde_json::json!({
                "runner_kind": "agentic_judge",
                "model_name": "test/judge-model",
            }),
        },
        request_envelope: None,
    };
    let baseline_registration = registration("typed-terminal-baseline");
    let changed_registration = registration("typed-terminal-changed");
    ledger::register_attempt(&db, &baseline_registration).expect("register baseline attempt");
    ledger::register_attempt(&db, &changed_registration).expect("register changed attempt");

    let mut terminal_outcome = typed_completed_outcome(&baseline.evals[0], true);
    terminal_outcome.judge_calibration_status = Some("unlocked".to_string());
    persist_report_with_registration(&db, &baseline, &baseline_registration, &terminal_outcome)
        .expect("persist baseline typed outcome");
    persist_report_with_registration(&db, &changed, &changed_registration, &terminal_outcome)
        .expect("persist changed report with the same typed outcome");

    let baseline_detail = ledger::show_attempt(&db, &baseline_registration.identity.attempt_id)
        .expect("show baseline attempt");
    let changed_detail = ledger::show_attempt(&db, &changed_registration.identity.attempt_id)
        .expect("show changed attempt");
    assert_eq!(
        baseline_detail.attempt.status,
        changed_detail.attempt.status
    );
    assert_eq!(
        baseline_detail.attempt.outcome,
        changed_detail.attempt.outcome
    );
    assert_eq!(
        baseline_detail.attempt.quality_eligible,
        changed_detail.attempt.quality_eligible
    );
    assert_eq!(
        baseline_detail.attempt.failure_class,
        changed_detail.attempt.failure_class
    );
    assert_eq!(
        baseline_detail.attempt.failure_code,
        changed_detail.attempt.failure_code
    );
    assert_eq!(
        baseline_detail.attempt.retryable,
        changed_detail.attempt.retryable
    );
    assert_eq!(
        baseline_detail.attempt.treatment_digest,
        changed_detail.attempt.treatment_digest
    );
    assert_eq!(
        baseline_detail.requested_treatment,
        changed_detail.requested_treatment
    );
    assert_eq!(
        changed_detail.attempt.judge_calibration_status.as_deref(),
        Some("unlocked")
    );
    assert_eq!(changed_detail.attempt.status, "completed");
    assert_eq!(changed_detail.attempt.outcome, "pass");
    assert!(changed_detail.attempt.quality_eligible);
    assert_eq!(changed_detail.attempt.failure_class, None);
    assert_eq!(changed_detail.attempt.failure_code, None);
}

#[test]
fn persists_a_failed_normalized_report_as_completed_fail() {
    let root = temp_dir("normalized-failure");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false))
        .expect("persist failed report");

    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list normalized attempts");
    assert_eq!(attempts.attempts.len(), 1);
    assert_eq!(attempts.attempts[0].status, "completed");
    assert_eq!(attempts.attempts[0].outcome, "fail");
    assert!(attempts.attempts[0].quality_eligible);
}

#[test]
fn compatibility_failure_rolls_back_the_normalized_attempt() {
    let root = temp_dir("normalized-rollback");
    let db = root.join("runs.sqlite");
    let connection = open_initialized(&db).expect("open rollback database");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_normalized_report_run
                 BEFORE INSERT ON run_records
                 BEGIN SELECT RAISE(ABORT, 'compatibility insert refused'); END;",
        )
        .expect("install compatibility failure trigger");
    drop(connection);

    let report = prompt_report(&root, "test/model-a", true);
    assert!(persist_report(&db, &report).is_err());
    let connection = Connection::open(&db).expect("reopen rollback database");
    let invocations: i64 = connection
        .query_row("SELECT count(*) FROM invocations", [], |row| row.get(0))
        .expect("count invocations");
    let attempts: i64 = connection
        .query_row("SELECT count(*) FROM eval_attempts", [], |row| row.get(0))
        .expect("count normalized attempts");
    assert_eq!(invocations, 0);
    assert_eq!(attempts, 0);
    let artifacts: i64 = connection
        .query_row("SELECT count(*) FROM eval_artifacts", [], |row| row.get(0))
        .expect("count artifact rows");
    assert_eq!(artifacts, 0);
    let report = ledger::verify(&db, Some(&ledger::artifacts_root(&db)))
        .expect("verify rolled-back persistence");
    assert!(report.ok, "rollback left integrity findings: {report:?}");
}

#[test]
fn persists_prompt_tracked_results_without_changing_score() {
    let root = temp_dir("persist-tracked");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    add_tracked_result(&report, "style", false);
    persist_report(&db, &report).expect("persist report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs[0].successes, 1);
    assert_eq!(list.runs[0].n, 1);
    assert_eq!(list.runs[0].point, Some(1.0));

    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    assert_eq!(
        detail.prompt_tasks[0].tracked_results,
        vec![StoredTrackedCheck {
            id: "style".to_string(),
            passed: false,
        }]
    );
}

#[test]
fn persist_report_reopens_an_existing_populated_db_without_data_loss() {
    // persist_report opens its own Connection per call (open_initialized),
    // so calling it twice against the same path is exactly the "reopen an
    // existing populated ledger" scenario a second `crucible run`
    // invocation hits in practice — not a simulated one.
    let root = temp_dir("reopen");
    let db = root.join("runs.sqlite");

    let first = prompt_report(&root, "test/model-a", true);
    persist_report(&db, &first).expect("persist first report into a fresh db");

    let second = prompt_report(&root, "test/model-b", false);
    persist_report(&db, &second)
        .expect("persist second report into the reopened, already-populated db");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs after reopen");
    assert_eq!(
        list.runs.len(),
        2,
        "both runs survive the reopen — init_schema's CREATE TABLE IF NOT \
             EXISTS does not clobber the first run's rows: {:?}",
        list.runs
    );
    let models: std::collections::HashSet<&str> = list
        .runs
        .iter()
        .filter_map(|run| run.model.as_deref())
        .collect();
    assert!(models.contains("test/model-a"), "{models:?}");
    assert!(models.contains("test/model-b"), "{models:?}");

    // Both rows are independently readable, not just listed — a reopen
    // that silently corrupted one run's detail rows while leaving the
    // summary row intact would slip past the count-only assertion above.
    for run in &list.runs {
        let detail = show_run(&db, &run.run_id).expect("show run after reopen");
        assert_eq!(detail.prompt_tasks.len(), 1);
    }
}

#[test]
fn omitted_prompt_temperature_stays_absent_in_the_card() {
    let root = temp_dir("no-temperature");
    let db = root.join("runs.sqlite");
    let report = prompt_report_with_temperature(&root, "test/model-a", true, None);
    persist_report(&db, &report).expect("persist report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    let card = detail
        .evaluation_card
        .as_ref()
        .expect("evaluation card is persisted");
    assert_eq!(card["provenance"]["model"], "test/model-a");
    assert!(
        card["provenance"].get("temperature").is_none(),
        "provider-default temperature must not be rewritten to 0.0: {card}"
    );
}

#[test]
fn missing_fixture_spec_path_does_not_abort_persistence() {
    let root = temp_dir("missing-fixture-spec");
    let db = root.join("runs.sqlite");
    let report = prompt_report(&root, "test/model-a", true);
    let prompt_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value =
        serde_json::from_str(&std::fs::read_to_string(prompt_path).expect("read prompt evidence"))
            .expect("prompt evidence is JSON");
    evidence["spec"] = serde_json::json!(root.join("missing-spec.json").display().to_string());
    std::fs::write(
        prompt_path,
        format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
    )
    .expect("rewrite prompt evidence");

    persist_report(&db, &report).expect("missing fixture refs do not abort persistence");
    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    let card = detail
        .evaluation_card
        .as_ref()
        .expect("evaluation card is persisted");
    assert!(
        card["provenance"].get("fixture_refs").is_none(),
        "unreadable fixture refs are omitted: {card}"
    );
}

#[test]
fn key_recall_does_not_materialize_pass_k_prompt_rows() {
    let root = temp_dir("key-recall-persist");
    let db = root.join("runs.sqlite");
    let report = pass_k_report(
        &root,
        "candidate-a",
        "arena-v2",
        "sha256:composition-a",
        2,
        true,
    );
    persist_report(&db, &report).expect("persist key-recall report");
    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("key-recall-v0"),
            ..Default::default()
        },
    )
    .expect("list key-recall run");
    assert_eq!(runs.runs.len(), 1);
    assert_eq!(
        runs.runs[0].config_id,
        pass_k_config_id(
            "review-arena",
            "arena-v2",
            "sha256:composition-a",
            "candidate-a",
        )
        .expect("compute execution identity")
    );
    let detail = show_run(&db, &runs.runs[0].run_id).expect("show key-recall run");
    assert!(detail.prompt_tasks.is_empty());
}

#[test]
fn pass_k_persistence_rejects_missing_metric_or_k() {
    for (case, remove_field, expected) in [
        ("missing-metric", "metric", "pass_k.score.metric"),
        ("missing-k", "k", "pass_k.k"),
    ] {
        let root = temp_dir(case);
        let db = root.join("runs.sqlite");
        let report = pass_k_report(&root, "candidate-a", "arena-v1", "sha256:same", 2, true);
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read pass^k evidence"),
        )
        .expect("parse pass^k evidence");
        if remove_field == "metric" {
            evidence["pass_k"]["score"]
                .as_object_mut()
                .expect("score object")
                .remove(remove_field);
        } else {
            evidence["pass_k"]
                .as_object_mut()
                .expect("pass_k object")
                .remove(remove_field);
        }
        std::fs::write(evidence_path, evidence.to_string()).expect("rewrite malformed evidence");

        let error = persist_report(&db, &report).expect_err("malformed metric/k refused");
        assert!(error.to_string().contains(expected), "{error:#}");
    }
}

#[test]
fn opening_the_run_ledger_sets_a_nonzero_busy_timeout() {
    // Every `open_initialized` call opens its own short-lived Connection
    // (list_runs, show_run, persist_report, compare_configs each open
    // independently), so concurrent readers/writers against the same
    // sqlite file are a real, not theoretical, contention path. Without a
    // busy_timeout pragma, SQLITE_BUSY surfaces immediately instead of
    // rusqlite retrying for a bounded window.
    let root = temp_dir("busy-timeout");
    let db = root.join("runs.sqlite");
    let conn = open_initialized(&db).expect("open a fresh run ledger");
    let busy_timeout_ms: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("read the busy_timeout pragma back");
    assert_eq!(
            busy_timeout_ms, RUN_LEDGER_BUSY_TIMEOUT_MS as i64,
            "run ledger connections must set the explicit busy_timeout, not rely on an implicit default"
        );
}

#[test]
fn merge_spec_metadata_preserves_daedalus_failure_detail() {
    let mut metadata = EvidenceMetadata::default();
    merge_spec_metadata(
        &mut metadata,
        "task-results.json",
        &serde_json::json!({
            "runner": "key_recall",
            "spec": "key-recall.json",
            "reliability_failure": {
                "task_id": "task",
                "run_id": "run",
                "trial": 0,
                "class": "execution",
                "stage": "run",
                "code": "daedalus_execution_failed",
                "retryable": false,
                "detail": "runner failed"
            }
        }),
    )
    .expect("structured Daedalus signal parses");
    let failure = metadata
        .reliability_failure
        .expect("failure metadata is carried");
    assert_eq!(failure.class, "execution");
    assert_eq!(failure.code, "daedalus_execution_failed");
    assert_eq!(failure.detail, "runner failed");
}

#[test]
fn typed_terminal_transition_classifies_daedalus_execution_failure() {
    let outcome = typed_reliability_outcome("execution", "daedalus_execution_failed");
    assert_eq!(outcome.status(), "failed");
    assert_eq!(outcome.outcome(), "unknown");
    assert!(!outcome.quality_eligible());
    assert_eq!(outcome.failure_class(), Some("execution"));
    assert_eq!(outcome.failure_code(), Some("daedalus_execution_failed"));
    assert_eq!(outcome.retryable(), Some(false));
    assert!(outcome.score().metric.is_none());
    assert!(outcome.score().point.is_none());
}

#[test]
fn typed_terminal_transition_classifies_daedalus_input_failure() {
    let outcome = typed_reliability_outcome("input", "daedalus_scorer_failed");
    assert_eq!(outcome.status(), "invalid");
    assert_eq!(outcome.outcome(), "unknown");
    assert!(!outcome.quality_eligible());
    assert_eq!(outcome.failure_class(), Some("input"));
    assert_eq!(outcome.failure_code(), Some("daedalus_scorer_failed"));
    assert_eq!(outcome.retryable(), Some(false));
    assert!(outcome.score().metric.is_none());
    assert!(outcome.score().point.is_none());
}
