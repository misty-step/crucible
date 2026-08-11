use super::*;
#[test]
fn agentic_judge_scores_real_tasks_and_confirms_the_canary() {
    let temp = std::env::temp_dir().join(format!("crucible-judge-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-smoke.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct, well-reasoned answer.".to_string(),
            rubric: "The answer must be correct and well-reasoned.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "canary".to_string(),
            candidate: "This answer is nonsense and ignores the question.".to_string(),
            rubric: "The answer must be correct and well-reasoned.".to_string(),
            expected_pass: Some(false),
            refuse_on_mismatch: true,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };

    // The real task's candidate earns VERDICT: PASS; the canary's bad
    // candidate correctly earns VERDICT: FAIL — the judge is not gaming.
    let client = QueuedModelClient::new(vec![
        "The answer is correct.\nVERDICT: PASS",
        "The answer does not address the rubric.\nVERDICT: FAIL",
    ]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs")
            .report;

    assert_eq!(report.score.metric, "judge_pass_rate");
    assert_eq!(report.score.successes, 1);
    assert_eq!(report.score.n, 1, "the canary is excluded from the score");
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("matched its expected verdict")),
        "notes record the canary's agreement: {:?}",
        report.notes
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json"))
        .expect("agentic judge evidence is written");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(
        evidence["schema_version"],
        "crucible.agentic_judge_evidence.v1"
    );
    assert_eq!(evidence["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(evidence["tasks"][0]["task_id"], "real-1");
    assert_eq!(evidence["tasks"][0]["passed"], true);
    assert_eq!(evidence["tasks"][1]["task_id"], "canary");
    assert_eq!(evidence["tasks"][1]["passed"], false);
    assert_eq!(evidence["tasks"][1]["expected_pass"], false);

    assert_eq!(
        evidence["calibration"]["schema_version"],
        "crucible.calibration_record.v1"
    );
    assert_eq!(evidence["calibration"]["judge_id"], "test/judge");
    assert_eq!(evidence["calibration"]["n"], 1);
    assert_eq!(evidence["calibration"]["agreement"], 1.0);
    assert_eq!(evidence["calibration"]["unlocked"], true);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("Calibration UNLOCKED")),
        "notes record the calibration unlock state: {:?}",
        report.notes
    );
}

#[test]
fn agentic_judge_calibration_locks_below_the_agreement_threshold() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-miscalibrated-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-miscalibrated.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    // One real task plus three non-refusing calibration probes; the judge
    // disagrees with two of three (agreement 1/3 ≈ 0.33 < 0.8 threshold).
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "calib-agree".to_string(),
            candidate: "Agrees with the judge.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(true),
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "calib-disagree-1".to_string(),
            candidate: "Disagrees with the judge.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(true),
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "calib-disagree-2".to_string(),
            candidate: "Also disagrees with the judge.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(false),
            refuse_on_mismatch: false,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec![
        "real task passes\nVERDICT: PASS",
        "agrees\nVERDICT: PASS",
        "disagrees with expected true\nVERDICT: FAIL",
        "disagrees with expected false\nVERDICT: PASS",
    ]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs; non-refusing calibration mismatches do not abort")
            .report;

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json"))
        .expect("agentic judge evidence is written");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["calibration"]["n"], 3);
    let agreement = evidence["calibration"]["agreement"].as_f64().unwrap();
    assert!(
        (agreement - (1.0 / 3.0)).abs() < 1e-9,
        "agreement is 1/3: {agreement}"
    );
    assert_eq!(
        evidence["calibration"]["unlocked"], false,
        "1/3 agreement does not clear the 0.8 threshold"
    );
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("Calibration LOCKED")),
        "notes record the diagnostic (locked) calibration state: {:?}",
        report.notes
    );

    // Confusion here is TP=1 (calib-agree), FN=1 (calib-disagree-1:
    // expected true, judge said false), FP=1 (calib-disagree-2: expected
    // false, judge said true), TN=0 — named FP/FN rate fields, not just
    // the aggregate agreement/κ (report §6 item 7 / §11).
    let fp_rate = evidence["calibration"]["false_positive_rate"]
        .as_f64()
        .unwrap();
    let fn_rate = evidence["calibration"]["false_negative_rate"]
        .as_f64()
        .unwrap();
    assert!(
        (fp_rate - 1.0).abs() < 1e-9,
        "FP rate is 1/(1+0): {fp_rate}"
    );
    assert!(
        (fn_rate - 0.5).abs() < 1e-9,
        "FN rate is 1/(1+1): {fn_rate}"
    );

    // Calibration unlock state is queryable across runs by a stable
    // licence key (model + judge prompt + calibration rubric set + task
    // family, backlog 970).
    let licence_key = evidence["calibration"]["licence_key"].as_str().unwrap();
    assert!(!licence_key.is_empty());
    assert!(licence_key.starts_with("judge-licence:v2:test/judge:"));
    assert!(
        licence_key.ends_with(":agentic-judge-smoke"),
        "the task family is folded into the licence key: {licence_key}"
    );

    // Fail-class precision/recall (backlog 970): TN=0, FN=1, FP=1 — the
    // judge never correctly called fail, so both are 0.0.
    assert_eq!(
        evidence["calibration"]["fail_class_precision"]
            .as_f64()
            .unwrap(),
        0.0
    );
    assert_eq!(
        evidence["calibration"]["fail_class_recall"]
            .as_f64()
            .unwrap(),
        0.0
    );
    assert_eq!(
        evidence["calibration"]["task_family"].as_str().unwrap(),
        "agentic-judge-smoke"
    );
    // No previous_evidence_path was configured, so no drift check ran.
    assert!(evidence["calibration"]["drift_flip_rate"].is_null());
}

#[test]
fn agentic_judge_refuses_the_run_when_the_canary_is_rubber_stamped() {
    let temp = std::env::temp_dir().join(format!("crucible-judge-gaming-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-gaming.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct, well-reasoned answer.".to_string(),
            rubric: "The answer must be correct and well-reasoned.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "canary".to_string(),
            candidate: "This answer is nonsense and ignores the question.".to_string(),
            rubric: "The answer must be correct and well-reasoned.".to_string(),
            expected_pass: Some(false),
            refuse_on_mismatch: true,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };

    // A rubber-stamping judge: it passes the canary's obviously-bad
    // candidate too. The guard must refuse the whole run.
    let client = QueuedModelClient::new(vec![
        "Looks fine.\nVERDICT: PASS",
        "Looks fine.\nVERDICT: PASS",
    ]);

    let err =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect_err("a rubber-stamped canary must refuse the run");
    assert!(
        err.to_string().contains("judge-gaming guard tripped"),
        "error names the judge-gaming guard: {err}"
    );
    assert!(
        !temp.join("agentic-judge-run.json").exists(),
        "a refused run must not persist evidence as if it were trusted"
    );
}

#[test]
fn agentic_judge_records_self_evaluation_bias_risk_when_judge_and_generator_share_a_family() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-bias-risk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-bias-risk.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let mut config = agentic_judge_config();
    config.model = "openai/gpt-4o".to_string();
    config.generator_model = Some("openai/gpt-4o-mini".to_string());
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "calib-1".to_string(),
            candidate: "Agrees.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(true),
            refuse_on_mismatch: false,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs")
            .report;

    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("Self-evaluation bias risk")),
        "notes surface the same-family risk rather than silently allowing it: {:?}",
        report.notes
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["calibration"]["self_evaluation_bias_risk"], true);
    assert_eq!(
        evidence["calibration"]["generator_id"],
        "openai/gpt-4o-mini"
    );
}

#[test]
fn agentic_judge_records_no_bias_risk_for_a_different_generator_family() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-no-bias-risk-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-no-bias-risk.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let mut config = agentic_judge_config();
    config.model = "openai/gpt-4o".to_string();
    config.generator_model = Some("anthropic/claude-opus-4".to_string());
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "calib-1".to_string(),
            candidate: "Agrees.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(true),
            refuse_on_mismatch: false,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs")
            .report;
    assert!(
        !report
            .notes
            .iter()
            .any(|note| note.contains("Self-evaluation bias risk")),
        "a different generator family must not raise a bias-risk note: {:?}",
        report.notes
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["calibration"]["self_evaluation_bias_risk"], false);
}

#[test]
fn agentic_judge_unknown_scored_verdict_is_excluded_not_coerced() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-unknown-scored-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-unknown-scored.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "real-2-ambiguous".to_string(),
            candidate: "An underspecified answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec![
        "real\nVERDICT: PASS",
        "not enough information in the rubric to decide\nVERDICT: UNKNOWN",
    ]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("an UNKNOWN scored verdict does not abort the run")
            .report;

    assert_eq!(
        report.score.n, 1,
        "the UNKNOWN task is excluded, not counted as a fail"
    );
    assert_eq!(report.score.successes, 1);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("excluded from the score's denominator")),
        "notes explain the exclusion: {:?}",
        report.notes
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["tasks"][1]["verdict"], "unknown");
    assert_eq!(
        evidence["tasks"][1]["passed"], false,
        "the legacy bool mirror never reads UNKNOWN as a pass"
    );
    assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 1);
    assert!(evidence["judge_stats"]["failure_rate"].as_f64().unwrap() > 0.0);
}

#[test]
fn agentic_judge_unknown_canary_verdict_does_not_trip_the_gaming_guard() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-unknown-canary-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-unknown-canary.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![
        AgenticJudgeTask {
            task_id: "real-1".to_string(),
            candidate: "A correct answer.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: None,
            refuse_on_mismatch: false,
            reference: None,
        },
        AgenticJudgeTask {
            task_id: "canary".to_string(),
            candidate: "Nonsense.".to_string(),
            rubric: "Must be correct.".to_string(),
            expected_pass: Some(false),
            refuse_on_mismatch: true,
            reference: None,
        },
    ];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    // An honest judge that admits it cannot tell on the canary. This is
    // not rubber-stamping (it never says PASS), so the guard must not
    // trip — but the disagreement/agreement measurement must exclude it.
    let client = QueuedModelClient::new(vec![
        "real\nVERDICT: PASS",
        "cannot determine from the given rubric\nVERDICT: UNKNOWN",
    ]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("an UNKNOWN verdict on a canary must not trip the judge-gaming guard")
            .report;

    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("returned UNKNOWN — diagnostic")),
        "notes record the excluded calibration probe: {:?}",
        report.notes
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert!(
        evidence["calibration"].is_null(),
        "no decisive calibration verdicts were measured: {evidence}"
    );
    assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 1);
}
