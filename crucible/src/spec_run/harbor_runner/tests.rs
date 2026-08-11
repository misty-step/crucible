use super::*;

fn task(passed: Option<bool>, reliability: bool) -> HarborTaskResult {
    HarborTaskResult {
        task_id: "task".to_string(),
        task_dir: "task".to_string(),
        agent: "agent".to_string(),
        harbor_task_ref: "task".to_string(),
        passed,
        reward: passed.map(|value| if value { 1.0 } else { 0.0 }),
        reward_breakdown: serde_json::Value::Null,
        reliability_failure: reliability
            .then_some(serde_json::json!({"code": "provider_policy_refused"})),
        latency_ms: 0,
        verifier_summary: None,
        artifacts: Vec::new(),
        evidence_json: serde_json::Value::Null,
    }
}

#[test]
fn mixed_quality_and_reliability_has_no_capability_point() {
    let (score, scored, passed, reliability_failures) = harbor_aggregate_score(&[
        task(Some(true), false),
        task(Some(true), false),
        task(None, true),
    ]);
    assert_eq!((scored, passed, reliability_failures), (2, 2, 1));
    assert!(score.point.is_none());
}
fn harbor_config() -> HarborRunConfig {
    HarborRunConfig {
        agent: "agent".to_string(),
        agent_import_path: None,
        model: Some("provider/model".to_string()),
        job_timeout_ms: Some(1),
        resource_envelope: None,
        agent_kwargs: BTreeMap::new(),
        agent_allowed_hosts: Vec::new(),
    }
}

fn harbor_spec() -> EvalSpec {
    serde_json::from_value(serde_json::json!({
        "id": "harbor-test",
        "task": "harbor task"
    }))
    .expect("minimal Harbor spec")
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "crucible-harbor-ledger-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch directory");
    root
}

#[test]
fn preflight_failure_finalizes_every_selected_task_without_provider_work() {
    let root = scratch("preflight-cleanup");
    let out = root.join("out");
    std::fs::create_dir_all(&out).expect("output directory");
    let db = root.join("ledger.sqlite");
    let spec = harbor_spec();
    let config = harbor_config();
    let tasks = [
        HarborTaskSpec {
            task_id: "first".to_string(),
            task_dir: "missing-first".to_string(),
        },
        HarborTaskSpec {
            task_id: "second".to_string(),
            task_dir: "missing-second".to_string(),
        },
    ];
    let selected = tasks.iter().collect::<Vec<_>>();
    let jobs_root = out.join("harbor-jobs");
    let mut ledger =
        NativeHarborLedger::new(db.clone(), out.clone(), config.clone(), jobs_root.clone());
    let preparation_error = prepare_harbor_run(&spec, Path::new("spec.json"), &config, &selected)
        .expect_err("preflight must fail before provider work");
    ledger
        .register_all(
            &spec,
            Path::new("spec.json"),
            "preflight-cleanup",
            &selected,
        )
        .expect("all Harbor preflight failures register");
    fail_harbor_run::<()>(
        &ledger,
        0,
        "harbor_command_invalid",
        preparation_error,
        &config,
        &jobs_root,
    )
    .expect_err("preflight failure must return the original error");

    let attempts = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter {
            source: Some("native_harbor".to_string()),
            ..Default::default()
        },
    )
    .expect("preflight terminal attempts");
    assert_eq!(attempts.attempts.len(), 2);
    for attempt in attempts.attempts {
        let detail = crate::run_store::ledger::show_attempt(&db, &attempt.attempt_id)
            .expect("preflight terminal attempt");
        assert_eq!(detail.attempt.status, "invalid");
        assert_eq!(detail.attempt.outcome, "unknown");
        assert_eq!(
            detail.attempt.failure_code.as_deref(),
            Some("harbor_command_invalid")
        );
        assert!(!detail.attempt.quality_eligible);
    }
}

#[test]
fn spawn_failure_is_finalized_with_cas_evidence() {
    let root = scratch("spawn-failure");
    let out = root.join("out");
    std::fs::create_dir_all(&out).expect("output directory");
    let db = root.join("ledger.sqlite");
    let spec = harbor_spec();
    let config = harbor_config();
    let task = HarborTaskSpec {
        task_id: "task".to_string(),
        task_dir: "task".to_string(),
    };
    let mut ledger = NativeHarborLedger::new(
        db.clone(),
        out.clone(),
        config.clone(),
        out.join("harbor-jobs"),
    );
    let attempt_index = ledger
        .register_one(&spec, Path::new("spec.json"), "execution-failure", &task)
        .expect("Harbor registration");
    let registration = ledger.attempts()[attempt_index].registration.clone();
    let started_at = ledger.attempts()[attempt_index].started_at.clone();
    std::thread::sleep(Duration::from_millis(1));
    let result = ledger
        .with_execution(attempt_index, |_| {
            harbor_reliability_result(
                &config,
                &task,
                Path::new("task"),
                &out.join("harbor-jobs"),
                "harbor_spawn_failed",
                "fake Harbor was unavailable",
                0,
            )
        })
        .expect("claimed reliability result");
    ledger
        .finalize_one(attempt_index, &result, None)
        .expect("terminal commit");

    let detail = crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id)
        .expect("query finalized attempt");
    assert_eq!(detail.attempt.status, "failed");
    assert_eq!(detail.attempt.outcome, "unknown");
    assert_eq!(
        detail.attempt.failure_code.as_deref(),
        Some("harbor_spawn_failed")
    );
    assert_eq!(detail.attempt.model.as_deref(), Some("provider/model"));
    assert_eq!(detail.attempt.observed_model, None);
    assert_eq!(detail.observed_treatment.get("observed_model_name"), None);
    let requested = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter {
            model: Some("provider/model".to_string()),
            ..Default::default()
        },
    )
    .expect("query requested model");
    assert_eq!(requested.attempts.len(), 1);
    let observed = crate::run_store::ledger::list_attempts(
        &db,
        &crate::run_store::ledger::AttemptListFilter {
            observed_model: Some("provider/model".to_string()),
            ..Default::default()
        },
    )
    .expect("query observed model");
    assert!(observed.attempts.is_empty());
    assert_eq!(
        detail.attempt.started_at.as_deref(),
        Some(started_at.as_str())
    );
    let finished_at = detail
        .attempt
        .finished_at
        .as_deref()
        .expect("finalization timestamp");
    assert_ne!(finished_at, started_at);
    assert!(!detail.artifacts.is_empty());
    assert!(detail
        .artifacts
        .iter()
        .all(|artifact| artifact.cas_uri.starts_with("cas://sha256/")));
}
#[test]
fn pre_execution_failure_uses_attempt_owned_evidence_only() {
    let root = scratch("reused-output");
    let jobs_root = root.join("harbor-jobs");
    let task = HarborTaskSpec {
        task_id: "task".to_string(),
        task_dir: "task".to_string(),
    };
    let run_dir = harbor_job_dir(&jobs_root, &task.task_id).expect("Harbor job path");
    std::fs::create_dir_all(&run_dir).expect("prior Harbor output");
    let stale = run_dir.join("prior-output.txt");
    std::fs::write(&stale, "previous attempt").expect("stale output");

    let result = harbor_reliability_result(
        &harbor_config(),
        &task,
        Path::new("task"),
        &jobs_root,
        "harbor_spawn_failed",
        "fake Harbor was unavailable",
        0,
    )
    .expect("reliability result");
    assert!(stale.exists(), "unrelated prior output must survive");
    assert!(result
        .artifacts
        .iter()
        .all(|path| !path.ends_with("prior-output.txt")));
    assert!(result
        .artifacts
        .iter()
        .all(|path| path.contains("_census-reliability-harbor-exec-")));
    assert_eq!(result.artifacts.len(), 2);
}

#[test]
fn readable_harbor_files_opens_sparse_files_without_buffering() {
    let root = scratch("sparse-readable");
    let verifier = root.join("verifier");
    std::fs::create_dir_all(&verifier).expect("verifier directory");
    let path = verifier.join("test-stdout.txt");
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .expect("sparse file");
    file.set_len(1u64 << 40).expect("sparse file length");
    drop(file);

    ensure_harbor_trial_evidence_readable(&root).expect("sparse evidence open");
    assert_eq!(
        readable_harbor_files(&root),
        vec![path.display().to_string()]
    );
}
