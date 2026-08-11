use super::*;
#[test]
fn agentic_judge_registration_precedes_handled_provider_failure() {
    let root = unique_temp_dir("ordinary-agentic-registration").expect("temp root");
    let db = root.join("runs.sqlite");
    let spec_path = root.join("agentic-judge.json");
    let output = root.join("output");
    let mut config = agentic_judge_config();
    config.credential_env = format!("CRUCIBLE_MISSING_AGENTIC_JUDGE_KEY_{}", std::process::id());
    config.generator_model = Some("test/generator".to_string());
    config.harness = Some("test-harness".to_string());
    config.tool_allowlist = vec!["read".to_string()];
    config.format_sensitivity_check = true;
    let mut spec = agentic_judge_spec();
    spec.runner = Some(RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config,
            tasks: vec![AgenticJudgeTask {
                task_id: "judge-task".to_string(),
                candidate: "candidate".to_string(),
                rubric: "must pass".to_string(),
                expected_pass: None,
                refuse_on_mismatch: false,
                reference: None,
            }],
        },
    });
    std::fs::write(
        &spec_path,
        serde_json::to_vec(&spec).expect("serialize spec"),
    )
    .expect("write spec");

    let error = run_and_persist_loaded_spec(
        &db,
        &spec,
        &spec_path,
        Some(&output),
        &RunOptions::default(),
        &[],
    )
    .expect_err("missing provider credentials should be handled as a failed run");
    assert!(error
        .to_string()
        .contains("CRUCIBLE_MISSING_AGENTIC_JUDGE_KEY"));

    let attempts = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter::default(),
    )
    .expect("list registered attempt");
    assert_eq!(attempts.attempts.len(), 1);
    assert_eq!(attempts.attempts[0].status, "failed");
    assert_eq!(
        attempts.attempts[0].harness.as_deref(),
        Some("test-harness")
    );
    let harness_attempts = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter {
            harness: Some("test-harness".to_string()),
            ..crate::run_store::ledger::AttemptListFilter::default()
        },
    )
    .expect("filter judge attempt by harness");
    assert_eq!(harness_attempts.attempts.len(), 1);
    assert_eq!(
        harness_attempts.attempts[0].attempt_id,
        attempts.attempts[0].attempt_id
    );
    let detail = crate::run_store::ledger::show_attempt(&db, &attempts.attempts[0].attempt_id)
        .expect("show registered attempt");
    assert_eq!(detail.requested_treatment["runner_kind"], "agentic_judge");
    assert_eq!(detail.requested_treatment["model_provider"], "open_router");
    assert_eq!(detail.requested_treatment["model_name"], "test/judge");
    assert_eq!(
        detail.requested_treatment["judge_prompt_hash"],
        stable_hash_bytes([&b"Grade the candidate against the rubric."[..]])
    );
    assert_eq!(detail.requested_treatment["temperature"], 0);
    assert_eq!(detail.requested_treatment["harness_name"], "test-harness");
    assert_eq!(
        detail.requested_treatment["tool_allowlist"],
        serde_json::json!(["read"])
    );
    assert_eq!(
        detail.requested_treatment["generator_model"],
        "test/generator"
    );
    assert_eq!(detail.requested_treatment["format_sensitivity_check"], true);
    let conn = rusqlite::Connection::open(&db).expect("open ordinary ledger");
    let statuses = conn
        .prepare(
            "SELECT status FROM eval_attempt_events
                 WHERE attempt_id = ?1 ORDER BY sequence",
        )
        .expect("prepare ordinary lifecycle query")
        .query_map(rusqlite::params![&attempts.attempts[0].attempt_id], |row| {
            row.get::<_, String>(0)
        })
        .expect("query ordinary lifecycle")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("collect ordinary lifecycle");
    assert_eq!(
        statuses,
        vec![
            "registered".to_string(),
            "executing".to_string(),
            "failed".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(root);
}
#[test]
fn ordinary_registration_survives_handled_runner_failure() {
    let root =
        std::env::temp_dir().join(format!("crucible-ordinary-failure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    let spec_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("evals/prompt-smoke-v0.json");
    let mut spec = super::load_spec(&spec_path).expect("prompt fixture");
    let absent_registration = super::ordinary_registration(
        &spec,
        &spec_path,
        &super::RunOptions::default(),
        "ordinary-prompt-without-harness".to_string(),
    )
    .expect("absent-harness registration");
    assert_eq!(absent_registration.treatment.harness_name, None);
    assert_eq!(
        absent_registration.treatment.requested["harness_name"],
        serde_json::Value::Null
    );
    let CorpusSpec::PromptBenchmark { config, .. } =
        &mut spec.runner.as_mut().expect("prompt runner").corpus
    else {
        panic!("prompt fixture must use prompt_benchmark");
    };
    config.harness = Some("ordinary-prompt-harness".to_string());
    let db = root.join("ledger.sqlite");
    let registration =
        super::register_ordinary_attempt(&db, &spec, &spec_path, &super::RunOptions::default())
            .expect("registration")
            .expect("prompt registration");
    assert_eq!(
        registration.treatment.harness_name.as_deref(),
        Some("ordinary-prompt-harness")
    );
    assert_eq!(
        registration.treatment.requested["harness_name"],
        "ordinary-prompt-harness"
    );
    super::finalize_ordinary_failure(
        &db,
        &root,
        &registration,
        &anyhow::anyhow!("synthetic provider failure"),
    )
    .expect("handled failure finalization");
    let detail = crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id)
        .expect("durable failed attempt");
    assert_eq!(detail.attempt.status, "failed");
    assert_eq!(detail.attempt.outcome, "unknown");
    assert_eq!(detail.attempt.failure_class.as_deref(), Some("execution"));
    assert_eq!(
        detail.attempt.failure_code.as_deref(),
        Some("runner_execution_failed")
    );
    assert_eq!(detail.attempt.retryable, Some(true));
    let harness_attempts = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter {
            harness: Some("ordinary-prompt-harness".to_string()),
            ..crate::run_store::ledger::AttemptListFilter::default()
        },
    )
    .expect("filter prompt attempt by harness");
    assert_eq!(harness_attempts.attempts.len(), 1);
    assert_eq!(
        harness_attempts.attempts[0].attempt_id,
        registration.identity.attempt_id
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn typed_failure_transitions_cover_execution_and_infrastructure_classes() {
    let execution = ordinary_failure_outcome(OrdinaryFailureTransition::Execution {
        attempt_id: "ordinary:test".to_string(),
        message: "provider failed".to_string(),
    });
    assert_eq!(execution.status(), "failed");
    assert_eq!(execution.outcome(), "unknown");
    assert_eq!(execution.failure_class(), Some("execution"));
    assert_eq!(execution.failure_code(), Some("runner_execution_failed"));
    assert!(!execution.quality_eligible());

    let infrastructure = ordinary_failure_outcome(OrdinaryFailureTransition::Persistence {
        report_path: "runs/test/run-report.json".to_string(),
        message: "database failed".to_string(),
    });
    assert_eq!(infrastructure.status(), "failed");
    assert_eq!(infrastructure.outcome(), "unknown");
    assert_eq!(infrastructure.failure_class(), Some("infrastructure"));
    assert_eq!(
        infrastructure.failure_code(),
        Some("run_persistence_failed")
    );
    assert!(!infrastructure.quality_eligible());
}
