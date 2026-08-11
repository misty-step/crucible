use super::*;

#[test]
fn persists_harbor_run_rows_and_artifact_pointers() {
    let root = temp_dir("persist-harbor");
    let db = root.join("runs.sqlite");
    let report = harbor_report(&root, "oracle", "crucible-smoke", true);
    let receipt = persist_report(&db, &report).expect("persist report");

    assert_eq!(receipt.run_records, 1);
    assert_eq!(receipt.prompt_task_results, 0);
    assert_eq!(receipt.harbor_task_results, 1);

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].runner_kind, "harbor_task");
    assert_eq!(list.runs[0].score_metric, "harbor_reward_pass_rate");
    // Harbor's --agent selection is recorded as the harness identity —
    // the same concept prompt/judge runs already track for their model
    // harness, applied honestly to a real coding agent in a container.
    assert_eq!(list.runs[0].harness.as_deref(), Some("oracle"));
    assert!(
        list.runs[0].config_id.starts_with("harbor:oracle:"),
        "harbor config id names the agent: {}",
        list.runs[0].config_id
    );

    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    assert_eq!(detail.prompt_tasks.len(), 0);
    assert_eq!(detail.harbor_tasks.len(), 1);
    let task = &detail.harbor_tasks[0];
    assert_eq!(task.passed, Some(true));
    assert_eq!(task.reward, Some(1.0));
    assert_eq!(
        task.reward_breakdown_json,
        serde_json::json!({"reward": 1.0})
    );
    assert_eq!(task.agent_name, "oracle");
    assert_eq!(task.harbor_task_ref, "misty-step/crucible-smoke");
    assert_eq!(task.latency_ms, Some(13000));
    assert_eq!(task.verifier_summary.as_deref(), Some("1"));
}

#[cfg(target_os = "linux")]
#[test]
fn native_harbor_aggregate_is_canonical_replayable_and_backup_safe() {
    let root = temp_dir("native-harbor-aggregate");
    let db = root.join("runs.sqlite");
    let report = harbor_report(&root, "oracle", "crucible-smoke", true);
    let aggregate_id = "native-harbor-aggregate";
    let registration = AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: aggregate_id.to_string(),
            idempotency_key: aggregate_id.to_string(),
            source: "native_harbor".to_string(),
            benchmark_id: report.evals[0].id.clone(),
            task_id: None,
        },
        definition: NormalizedDefinition {
            eval_id: report.evals[0].id.clone(),
            schema_version: Some("crucible.eval_spec.v1".to_string()),
            definition: serde_json::json!({"id": report.evals[0].id}),
            source_repo: None,
            source_revision: None,
        },
        treatment: RequestedTreatment {
            model_provider: None,
            model_name: None,
            reasoning_effort: None,
            harness_name: Some("oracle".to_string()),
            harness_version: Some("0.13.1".to_string()),
            composition: None,
            requested: serde_json::json!({
                "runner_kind": "harbor_task",
                "agent": "oracle",
            }),
        },
        request_envelope: None,
    };
    let terminal_outcome = typed_completed_outcome(&report.evals[0], true);

    let mut child = registration.clone();
    child.identity.attempt_id = "native-harbor-child".to_string();
    child.identity.idempotency_key = child.identity.attempt_id.clone();
    child.identity.task_id = Some("crucible-smoke".to_string());
    ledger::register_attempt(&db, &child).expect("register existing Harbor child");
    ledger::finalize_attempt(
        &db,
        &child,
        &terminal_outcome,
        Path::new(&report.output_dir),
    )
    .expect("finalize existing Harbor child");
    let child_before =
        ledger::show_attempt(&db, &child.identity.attempt_id).expect("show Harbor child");

    ledger::register_attempt(&db, &registration).expect("register Harbor aggregate");
    let first = persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
        .expect("persist native Harbor aggregate");
    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list Harbor attempts");
    assert_eq!(attempts.attempts.len(), 2);
    let aggregate = ledger::show_attempt(&db, aggregate_id).expect("show Harbor aggregate");
    assert_eq!(aggregate.attempt.task_id, None);
    assert_eq!(aggregate.attempt.status, "completed");
    assert_eq!(aggregate.artifacts.len(), report.evals[0].artifacts.len());
    assert!(aggregate
        .artifacts
        .iter()
        .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
    let child_after =
        ledger::show_attempt(&db, &child.identity.attempt_id).expect("show Harbor child");
    assert_eq!(child_after.record, child_before.record);
    assert_eq!(child_after.events.len(), child_before.events.len());

    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some(report.evals[0].id.as_str()),
            ..Default::default()
        },
    )
    .expect("list Harbor aggregate projection");
    let projected = show_run(&db, &runs.runs[0].run_id).expect("show Harbor projection");
    assert_eq!(projected.artifacts.len(), report.evals[0].artifacts.len());

    let cas = ledger::artifacts_root(&db);
    let preserved = aggregate
        .artifacts
        .iter()
        .map(|artifact| {
            let path = ledger::resolve_artifact_uri(&db, &cas, &artifact.cas_uri)
                .expect("resolve aggregate artifact");
            (
                artifact.sha256.clone(),
                std::fs::read(path).expect("read aggregate artifact"),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for source in &report.evals[0].artifacts {
        std::fs::remove_file(source).expect("delete loose Harbor output");
    }

    let second = persist_report_with_registration(&db, &report, &registration, &terminal_outcome)
        .expect("replay native Harbor aggregate");
    assert_eq!(second.invocation_id, first.invocation_id);
    let replayed = ledger::show_attempt(&db, aggregate_id).expect("show replayed aggregate");
    assert_eq!(
        replayed.attempt.record_digest,
        aggregate.attempt.record_digest
    );

    let backup = root.join("backup");
    let backup_report = ledger::backup(&db, &cas, &backup).expect("backup Harbor aggregate");
    assert_eq!(backup_report.artifacts, preserved.len());
    let restored_db = root.join("restored/runs.sqlite");
    let restored_cas = root.join("restored-artifacts");
    ledger::restore(&backup, &restored_db, &restored_cas).expect("restore Harbor aggregate");
    let restored =
        ledger::show_attempt(&restored_db, aggregate_id).expect("show restored aggregate");
    assert_eq!(
        restored
            .artifacts
            .iter()
            .map(|artifact| artifact.sha256.as_str())
            .collect::<Vec<_>>(),
        aggregate
            .artifacts
            .iter()
            .map(|artifact| artifact.sha256.as_str())
            .collect::<Vec<_>>()
    );
    for artifact in restored.artifacts {
        let path = ledger::resolve_artifact_uri(&restored_db, &restored_cas, &artifact.cas_uri)
            .expect("resolve restored aggregate artifact");
        assert_eq!(
            std::fs::read(path).expect("read restored aggregate artifact"),
            preserved[&artifact.sha256]
        );
    }
}

#[test]
fn persists_harbor_reliability_without_a_quality_outcome() {
    let root = temp_dir("persist-harbor-reliability");
    let db = root.join("runs.sqlite");
    let report = harbor_report(&root, "oracle", "quality-task", true);
    add_harbor_reliability_task(&report, "reliability-task");
    let receipt = persist_report(&db, &report).expect("persist report");
    assert_eq!(receipt.harbor_task_results, 2);

    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list Harbor runs");
    let detail = show_run(&db, &runs.runs[0].run_id).expect("show run");
    let reliability = detail
        .harbor_tasks
        .iter()
        .find(|task| task.task_id == "reliability-task")
        .expect("reliability row");
    assert_eq!(reliability.passed, None);
    assert_eq!(reliability.reward, None);
    assert_eq!(
        reliability.reliability_failure.as_ref().unwrap()["code"],
        "provider_rate_limited"
    );
    let attempts = ledger::list_attempts(&db, &ledger::AttemptListFilter::default())
        .expect("list normalized Harbor attempts");
    assert!(
        attempts.attempts.is_empty(),
        "legacy Harbor aggregate projections must not create a normalized attempt"
    );
}

#[test]
fn harbor_declared_quality_true_cannot_override_missing_outcome_or_failure() {
    let root = temp_dir("persist-harbor-eligibility");
    let db = root.join("runs.sqlite");
    let report = harbor_report(&root, "oracle", "quality-task", true);
    let evidence_path = Path::new(&report.evals[0].artifacts[1]);
    let mut evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(evidence_path).expect("read Harbor evidence"),
    )
    .expect("Harbor evidence is JSON");
    evidence["tasks"]
        .as_array_mut()
        .expect("Harbor tasks")
        .extend([
            serde_json::json!({
                "task_id": "missing-outcome",
                "agent": "oracle",
                "quality_eligible": true,
                "passed": null,
                "reward": null
            }),
            serde_json::json!({
                "task_id": "declared-failure",
                "agent": "oracle",
                "quality_eligible": true,
                "passed": true,
                "reward": 1.0,
                "reliability_failure": {
                    "code": "provider_rate_limited",
                    "retryable": true
                }
            }),
            serde_json::json!({
                "task_id": "declared-false",
                "agent": "oracle",
                "quality_eligible": false,
                "passed": true,
                "reward": 1.0
            }),
        ]);
    std::fs::write(
        evidence_path,
        serde_json::to_string_pretty(&evidence).unwrap(),
    )
    .expect("rewrite Harbor eligibility evidence");
    persist_report(&db, &report).expect("persist Harbor eligibility report");

    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list Harbor eligibility run");
    let detail = show_run(&db, &runs.runs[0].run_id).expect("show Harbor eligibility run");
    let missing = detail
        .harbor_tasks
        .iter()
        .find(|task| task.task_id == "missing-outcome")
        .expect("missing outcome row");
    assert_eq!(missing.passed, None);
    assert_eq!(missing.reward, None);
    assert_eq!(
        missing.reliability_failure.as_ref().unwrap()["code"],
        "harbor_outcome_missing"
    );

    let failure = detail
        .harbor_tasks
        .iter()
        .find(|task| task.task_id == "declared-failure")
        .expect("declared failure row");
    assert_eq!(failure.passed, None);
    assert_eq!(failure.reward, None);
    assert_eq!(
        failure.reliability_failure.as_ref().unwrap()["code"],
        "provider_rate_limited"
    );

    let declared_false = detail
        .harbor_tasks
        .iter()
        .find(|task| task.task_id == "declared-false")
        .expect("declared false row");
    assert_eq!(declared_false.passed, None);
    assert_eq!(declared_false.reward, None);
    assert_eq!(
        declared_false.reliability_failure.as_ref().unwrap()["code"],
        "harbor_outcome_missing"
    );
}

#[test]
fn compares_harbor_runs_by_paired_mcnemar_over_shared_task_ids() {
    // Both runs use the fixed task id "crucible-smoke", and neither run
    // has any prompt_task_results rows — this exercises the fallback path
    // in compare_configs that reads harbor_task_results through the same
    // generalized paired_mcnemar<T: TaskOutcome> prompt runs use.
    let root = temp_dir("compare-harbor");
    let db = root.join("runs.sqlite");
    let left = harbor_report(&root, "oracle", "crucible-smoke", false);
    let right = harbor_report(&root, "claude-code", "crucible-smoke", true);
    add_harbor_reliability_task(&left, "shared-reliability");
    add_harbor_reliability_task(&right, "shared-reliability");
    persist_report(&db, &left).expect("persist left");
    persist_report(&db, &right).expect("persist right");
    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list Harbor runs");
    let config_left = runs
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("oracle"))
        .expect("oracle run")
        .config_id
        .clone();
    let config_right = runs
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("claude-code"))
        .expect("claude-code run")
        .config_id
        .clone();

    let comparison = compare_configs(
        &db,
        "harbor-smoke-v0",
        &config_left,
        &config_right,
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.comparison_kind, "paired_mcnemar");
    assert_eq!(comparison.common_tasks, 1);
    let paired = comparison.paired.expect("paired outcome present");
    // left failed & right passed on the one shared task: b = 0, c = 1.
    assert_eq!(paired.b, 0);
    assert_eq!(paired.c, 1);
}

#[test]
fn compares_harbor_runs_without_shared_task_ids_falls_back_to_unpaired_delta() {
    let root = temp_dir("compare-harbor-no-overlap");
    let db = root.join("runs.sqlite");
    persist_report(&db, &harbor_report(&root, "oracle", "task-a", true)).expect("persist left");
    persist_report(&db, &harbor_report(&root, "claude-code", "task-b", true))
        .expect("persist right");
    let runs = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list Harbor runs");
    let config_left = runs
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("oracle"))
        .expect("oracle run")
        .config_id
        .clone();
    let config_right = runs
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("claude-code"))
        .expect("claude-code run")
        .config_id
        .clone();

    let comparison = compare_configs(
        &db,
        "harbor-smoke-v0",
        &config_left,
        &config_right,
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(
        comparison.comparison_kind,
        "latest_unpaired_descriptive_delta"
    );
    assert_eq!(comparison.common_tasks, 0);
    assert!(comparison.paired.is_none());
}
