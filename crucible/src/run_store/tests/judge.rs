use super::*;

#[test]
fn judge_calibration_licence_is_queryable_across_runs() {
    let root = temp_dir("judge-licence");
    let db = root.join("runs.sqlite");
    let licence_key = "judge-licence:v1:test/judge-model:hash-a:hash-b";

    assert!(
        judge_licence_status(&db, licence_key)
            .expect("query before any run")
            .is_none(),
        "no run has measured this identity yet — reads as locked/unlicensed"
    );

    let report =
        agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, true);
    persist_report(&db, &report).expect("persist judge report with calibration");

    let status = judge_licence_status(&db, licence_key)
        .expect("query after a run")
        .expect("a licence now exists for this key");
    assert_eq!(status.judge_model, "test/judge-model");
    assert!(status.unlocked);
    assert_eq!(status.n, 5);
    assert!((status.agreement - 0.9).abs() < 1e-9);
    assert_eq!(status.generator_id.as_deref(), Some("test/generator"));
    assert_eq!(status.calibration_json["licence_key"], licence_key);
}

#[test]
fn judge_calibration_licence_is_invalidated_by_a_different_key() {
    // Same judge model, but a different prompt/rubric identity (a
    // different licence key) — querying the OLD key after a run measured
    // under a NEW key must not resurrect a stale unlock: the two keys are
    // simply unrelated rows.
    let root = temp_dir("judge-licence-invalidate");
    let db = root.join("runs.sqlite");
    let old_key = "judge-licence:v1:test/judge-model:old-prompt-hash:old-rubric-hash";
    let new_key = "judge-licence:v1:test/judge-model:new-prompt-hash:new-rubric-hash";

    let old_report =
        agentic_judge_report_with_calibration(&root, "test/judge-model", old_key, true);
    persist_report(&db, &old_report).expect("persist run under the old key");
    assert!(
        judge_licence_status(&db, old_key)
            .expect("query old key")
            .expect("old key is licensed")
            .unlocked
    );

    // A prompt/rubric change yields a new key; that new identity starts
    // unmeasured even though the same judge model already has a licence
    // under the old key.
    assert!(
        judge_licence_status(&db, new_key)
            .expect("query new key")
            .is_none(),
        "a changed prompt/rubric must not inherit the old key's unlock state"
    );
}

#[test]
fn judge_calibration_licence_reflects_the_latest_measurement_under_the_same_key() {
    let root = temp_dir("judge-licence-update");
    let db = root.join("runs.sqlite");
    let licence_key = "judge-licence:v1:test/judge-model:hash-a:hash-b";

    let locked_report =
        agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, false);
    persist_report(&db, &locked_report).expect("persist the locked run");
    assert!(
        !judge_licence_status(&db, licence_key)
            .unwrap()
            .unwrap()
            .unlocked
    );

    let unlocked_report =
        agentic_judge_report_with_calibration(&root, "test/judge-model", licence_key, true);
    persist_report(&db, &unlocked_report).expect("persist the unlocked run");
    assert!(
        judge_licence_status(&db, licence_key)
            .unwrap()
            .unwrap()
            .unlocked,
        "a later run under the same licence key updates the standing licence"
    );
}

#[test]
fn persists_agentic_judge_provenance_under_a_distinct_config_namespace() {
    let root = temp_dir("judge-persist");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report(&root, "test/judge-model", true);
    persist_report(&db, &report).expect("persist judge report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("agentic-judge-smoke"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].runner_kind, "agentic_judge");
    assert_eq!(list.runs[0].model.as_deref(), Some("test/judge-model"));
    assert!(
        list.runs[0].config_id.starts_with("judge:"),
        "judge runs get a distinct config namespace from prompt runs: {}",
        list.runs[0].config_id
    );

    let detail = show_run(&db, &list.runs[0].run_id).expect("show run");
    assert_eq!(detail.prompt_tasks.len(), 1);
    assert_eq!(detail.prompt_tasks[0].task_id, "real-1");
    let card = detail
        .evaluation_card
        .as_ref()
        .expect("evaluation card is persisted");
    assert_eq!(
        card["provenance"]["model"], "test/judge-model",
        "the judge model is recorded as run provenance"
    );
    assert_eq!(card["provenance"]["prompt_hash"], "fnv1a64:judge-prompt");
    assert_eq!(card["provenance"]["rubric_hash"], "fnv1a64:judge-rubric");
}

#[test]
fn a_locked_judge_run_persists_as_untrusted() {
    let root = temp_dir("judge-untrusted");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report_with_calibration(
        &root,
        "test/judge-model",
        "judge-licence:v2:test/judge-model:hash-a:hash-b:agentic-judge-smoke",
        false,
    );
    persist_report(&db, &report).expect("persist locked judge report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("agentic-judge-smoke"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert!(
        !list.runs[0].trusted,
        "a run whose calibration did not unlock must persist as untrusted"
    );
    let normalized = ledger::list_attempts(
        &db,
        &ledger::AttemptListFilter {
            benchmark_id: Some("agentic-judge-smoke".to_string()),
            ..Default::default()
        },
    )
    .expect("query normalized locked judge attempt");
    assert_eq!(normalized.attempts.len(), 1);
    assert_eq!(normalized.attempts[0].outcome, "pass");
    assert!(!normalized.attempts[0].quality_eligible);
    assert_eq!(normalized.attempts[0].score, Some(1.0));
    let detail = ledger::show_attempt(&db, &normalized.attempts[0].attempt_id)
        .expect("show normalized locked judge attempt");
    assert_eq!(detail.record["terminal"]["score"]["point"], 1.0);
}

#[test]
fn zero_sample_normalized_outcome_erases_score_fields() {
    let root = temp_dir("normalized-zero-sample");
    let db = root.join("runs.sqlite");
    let mut report = agentic_judge_report(&root, "test/judge-model", true);
    report.evals[0].score.successes = 0;
    report.evals[0].score.n = 0;
    report.evals[0].score.point = None;
    report.evals[0].score.lower = 0.0;
    report.evals[0].score.upper = 0.0;
    persist_report(&db, &report).expect("persist zero-sample report");

    let normalized = ledger::list_attempts(
        &db,
        &ledger::AttemptListFilter {
            benchmark_id: Some("agentic-judge-smoke".to_string()),
            ..Default::default()
        },
    )
    .expect("query zero-sample normalized attempt");
    assert_eq!(normalized.attempts.len(), 1);
    assert_eq!(normalized.attempts[0].outcome, "unknown");
    assert!(!normalized.attempts[0].quality_eligible);
    assert_eq!(normalized.attempts[0].score, None);
    let detail = ledger::show_attempt(&db, &normalized.attempts[0].attempt_id)
        .expect("show zero-sample normalized attempt");
    assert_eq!(detail.record["terminal"]["score"], serde_json::json!({}));
}

#[test]
fn an_unlocked_judge_run_persists_as_trusted() {
    let root = temp_dir("judge-trusted");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report_with_calibration(
        &root,
        "test/judge-model",
        "judge-licence:v2:test/judge-model:hash-a:hash-b:agentic-judge-smoke",
        true,
    );
    persist_report(&db, &report).expect("persist unlocked judge report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("agentic-judge-smoke"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert!(
        list.runs[0].trusted,
        "a run whose calibration unlocked must persist as trusted"
    );
    let normalized = ledger::list_attempts(
        &db,
        &ledger::AttemptListFilter {
            judge_calibration_status: Some("unlocked".to_string()),
            ..Default::default()
        },
    )
    .expect("query normalized calibration status");
    assert_eq!(normalized.attempts.len(), 1);
    assert_eq!(
        normalized.attempts[0].judge_calibration_status.as_deref(),
        Some("unlocked")
    );
}

#[test]
fn a_judge_run_with_no_calibration_measured_persists_as_untrusted() {
    // `agentic_judge_report` (unlike `agentic_judge_report_with_calibration`)
    // writes no "calibration" key at all — an unmeasured judge, which must
    // read as untrusted (diagnostic, not licensed), not silently trusted.
    let root = temp_dir("judge-unmeasured");
    let db = root.join("runs.sqlite");
    let report = agentic_judge_report(&root, "test/judge-model", true);
    persist_report(&db, &report).expect("persist unmeasured judge report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("agentic-judge-smoke"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert!(
        !list.runs[0].trusted,
        "a judge run that never declared calibration tasks has no measured licence \
             and must persist as untrusted, not silently trusted"
    );
    let normalized = ledger::list_attempts(
        &db,
        &ledger::AttemptListFilter {
            judge_calibration_status: Some("missing".to_string()),
            ..Default::default()
        },
    )
    .expect("query missing calibration status");
    assert_eq!(normalized.attempts.len(), 1);
}

#[test]
fn a_non_judge_run_always_persists_as_trusted() {
    // The calibration gate does not apply to prompt_benchmark/key_recall/
    // harbor_task — they carry no CalibrationRecord concept at all.
    let root = temp_dir("non-judge-trusted");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", true))
        .expect("persist prompt report");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert!(
        list.runs[0].trusted,
        "a non-judge runner kind is always trusted; the gate is judge-specific"
    );
}

#[test]
fn compare_configs_refuses_a_comparison_involving_an_untrusted_run() {
    let root = temp_dir("compare-untrusted");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &agentic_judge_report_with_calibration(
            &root,
            "test/judge-a",
            "judge-licence:v2:test/judge-a:hash-a:hash-b:agentic-judge-smoke",
            false, // locked
        ),
    )
    .expect("persist locked judge run");
    persist_report(
        &db,
        &agentic_judge_report_with_calibration(
            &root,
            "test/judge-b",
            "judge-licence:v2:test/judge-b:hash-a:hash-b:agentic-judge-smoke",
            true, // unlocked
        ),
    )
    .expect("persist unlocked judge run");

    let comparison = compare_configs(
        &db,
        "agentic-judge-smoke",
        "test/judge-a",
        "test/judge-b",
        0.05,
        false,
    )
    .expect("compare configs");

    assert_eq!(comparison.comparison_kind, "untrusted_run_refused");
    assert!(
        comparison.paired.is_none(),
        "a refused comparison must not carry a paired verdict a findings \
             journal could read as a signal"
    );
    assert!(comparison.resolution.is_none());
    assert_eq!(comparison.common_tasks, 0);
    assert!(!comparison.left.trusted);
    assert!(comparison.right.trusted);
}

#[test]
fn unknown_agentic_task_is_visible_but_excluded_from_quality_comparison() {
    let root = temp_dir("compare-unknown-agentic-task");
    let db = root.join("runs.sqlite");
    let mut left = agentic_judge_report_with_calibration(
        &root,
        "test/judge-a",
        "judge-licence:v2:test/judge-a:hash-a:hash-b:agentic-judge-smoke",
        true,
    );
    let mut right = agentic_judge_report_with_calibration(
        &root,
        "test/judge-b",
        "judge-licence:v2:test/judge-b:hash-a:hash-b:agentic-judge-smoke",
        true,
    );

    for report in [&mut left, &mut right] {
        let evidence_path = Path::new(&report.evals[0].artifacts[1]);
        let mut evidence: Value = serde_json::from_str(
            &std::fs::read_to_string(evidence_path).expect("read judge evidence"),
        )
        .expect("judge evidence is JSON");
        let mut pass = evidence["tasks"][0].clone();
        pass["class"] = serde_json::json!("judge_quality");
        pass["verdict"] = serde_json::json!("pass");
        let mut unknown = pass.clone();
        unknown["task_id"] = serde_json::json!("unknown-1");
        unknown["rubric_hash"] = serde_json::json!("fnv1a64:unknown-rubric");
        unknown["verdict"] = serde_json::json!("unknown");
        unknown["passed"] = serde_json::json!(false);
        unknown["output"] = serde_json::json!("VERDICT: UNKNOWN\nunclear");
        unknown["pass_k_all_trials_matched"] = serde_json::json!(false);
        evidence["tasks"] = serde_json::json!([pass, unknown]);
        evidence["score"]["successes"] = serde_json::json!(1);
        evidence["score"]["n"] = serde_json::json!(1);
        evidence["score"]["point"] = serde_json::json!(1.0);
        evidence["totals"]["tasks"] = serde_json::json!(2);
        evidence["totals"]["passed"] = serde_json::json!(1);
        evidence["totals"]["failed"] = serde_json::json!(0);
        std::fs::write(
            evidence_path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("rewrite judge evidence");
    }

    persist_report(&db, &left).expect("persist left judge report");
    persist_report(&db, &right).expect("persist right judge report");
    let runs = list_runs(&db, RunListFilter::default()).expect("list judge runs");
    assert_eq!(runs.runs.len(), 2);
    let left_run = runs
        .runs
        .iter()
        .find(|run| run.model.as_deref() == Some("test/judge-a"))
        .expect("left judge run");
    let detail = show_run(&db, &left_run.run_id).expect("show left judge run");
    assert_eq!(detail.prompt_tasks.len(), 2);
    let pass = detail
        .prompt_tasks
        .iter()
        .find(|task| task.task_id == "real-1")
        .expect("decisive task remains queryable");
    assert!(pass.quality_eligible);
    assert!(
        serde_json::to_value(pass)
            .expect("serialize decisive task")
            .get("quality_eligible")
            .is_none(),
        "decisive row JSON keeps the legacy field set"
    );
    let unknown = detail
        .prompt_tasks
        .iter()
        .find(|task| task.task_id == "unknown-1")
        .expect("unknown task remains queryable");
    assert!(!unknown.quality_eligible);
    assert!(!unknown.passed);
    assert_eq!(unknown.evidence_json["verdict"], "unknown");
    assert_eq!(
        serde_json::to_value(unknown).expect("serialize unknown task")["quality_eligible"],
        false
    );

    let comparison = compare_configs(
        &db,
        "agentic-judge-smoke",
        "test/judge-a",
        "test/judge-b",
        0.05,
        false,
    )
    .expect("compare judge runs");
    assert_eq!(comparison.comparison_kind, "paired_mcnemar");
    assert_eq!(comparison.common_tasks, 1);
    let paired = comparison.paired.expect("paired decisive task");
    assert_eq!(paired.b, 0);
    assert_eq!(paired.c, 0);
    let class = comparison
        .class_breakdowns
        .iter()
        .find(|class| class.class == "judge_quality")
        .expect("eligible judge class");
    assert_eq!(class.left_successes, 1);
    assert_eq!(class.left_n, 1);
    assert_eq!(class.right_successes, 1);
    assert_eq!(class.right_n, 1);
    assert_eq!(class.common_tasks, 1);
}
