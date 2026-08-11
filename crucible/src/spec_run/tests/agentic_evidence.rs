use super::*;
#[test]
fn agentic_judge_evidence_records_judge_run_stats() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-run-stats-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-run-stats.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![AgenticJudgeTask {
        task_id: "real-1".to_string(),
        candidate: "A correct answer.".to_string(),
        rubric: "Must be correct.".to_string(),
        expected_pass: None,
        refuse_on_mismatch: false,
        reference: None,
    }];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["judge_stats"]["call_count"], 1);
    assert_eq!(evidence["judge_stats"]["unknown_verdict_count"], 0);
    assert_eq!(evidence["judge_stats"]["failure_rate"], 0.0);
    assert!(evidence["judge_stats"]["total_cost_usd"].is_number());
    assert!(evidence["judge_stats"]["total_latency_ms"].is_u64());
}

#[test]
fn agentic_judge_injects_reference_exemplar_labeled_not_as_the_candidate() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-reference-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-reference.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![AgenticJudgeTask {
        task_id: "real-1".to_string(),
        candidate: "A partially correct answer.".to_string(),
        rubric: "Must fully answer the question.".to_string(),
        expected_pass: None,
        refuse_on_mismatch: false,
        reference: Some("The known-perfect answer text.".to_string()),
    }];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    let prompts = client.recorded_prompts();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("The known-perfect answer text."),
        "the reference exemplar is injected into the judge's prompt: {:?}",
        prompts[0]
    );
    assert!(
            prompts[0].contains("known-perfect exemplar"),
            "the reference is labeled as a known-perfect exemplar, not presented as the candidate: {:?}",
            prompts[0]
        );
    assert!(
        prompts[0].contains("A partially correct answer."),
        "the actual candidate is still present and distinguishable from the reference: {:?}",
        prompts[0]
    );
}

#[test]
fn agentic_judge_omits_the_reference_block_when_no_reference_is_declared() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-no-reference-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-no-reference.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![AgenticJudgeTask {
        task_id: "real-1".to_string(),
        candidate: "An answer.".to_string(),
        rubric: "Must be correct.".to_string(),
        expected_pass: None,
        refuse_on_mismatch: false,
        reference: None,
    }];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    let prompts = client.recorded_prompts();
    assert!(
        !prompts[0].contains("known-perfect exemplar"),
        "no reference block appears when the task declares no reference: {:?}",
        prompts[0]
    );
}

#[test]
fn format_sensitivity_check_records_a_zero_flip_rate_when_the_judge_is_stable() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-format-sensitivity-stable-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-format-sensitivity-stable.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let mut config = agentic_judge_config();
    config.format_sensitivity_check = true;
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
    // Two ordinary calls, then one format-sensitivity re-probe of the one
    // decisive calibration item ("calib-1") — same verdict both times, so
    // the flip rate is 0.0, not None (checked, and stable).
    let client = QueuedModelClient::new(vec![
        "real\nVERDICT: PASS",
        "agrees\nVERDICT: PASS",
        "still agrees under reordering\nVERDICT: PASS",
    ]);

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    let prompts = client.recorded_prompts();
    assert_eq!(
        prompts.len(),
        3,
        "the probe call is a real extra model call"
    );
    assert!(
        prompts[2].starts_with("Candidate output:"),
        "the format-sensitivity probe reorders the prompt (candidate section first): {:?}",
        prompts[2]
    );

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["calibration"]["format_sensitivity_flip_rate"], 0.0);
    assert_eq!(evidence["calibration"]["format_sensitivity_n"], 1);
}

#[test]
fn format_sensitivity_check_records_a_nonzero_flip_rate_when_the_judge_is_fragile() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-format-sensitivity-fragile-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-format-sensitivity-fragile.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let mut config = agentic_judge_config();
    config.format_sensitivity_check = true;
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
    // Original verdict PASS; the cosmetically reordered re-probe flips to
    // FAIL — a judge whose verdict is sensitive to a purely cosmetic
    // perturbation, which the flip rate must surface.
    let client = QueuedModelClient::new(vec![
        "real\nVERDICT: PASS",
        "agrees\nVERDICT: PASS",
        "flips under reordering\nVERDICT: FAIL",
    ]);

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs; format-sensitivity flips do not abort the run");

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["calibration"]["format_sensitivity_flip_rate"], 1.0);
    assert_eq!(evidence["calibration"]["format_sensitivity_n"], 1);
}

#[test]
fn format_sensitivity_check_is_opt_in_and_absent_by_default() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-format-sensitivity-off-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-format-sensitivity-off.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config(); // format_sensitivity_check: false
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

    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    assert_eq!(
        client.recorded_prompts().len(),
        2,
        "no extra probe call is made when format_sensitivity_check is false"
    );
    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert!(
        evidence["calibration"]["format_sensitivity_flip_rate"].is_null(),
        "an unrun check reports None, not a fabricated rate: {evidence}"
    );
    assert_eq!(evidence["calibration"]["format_sensitivity_n"], 0);
}

#[test]
fn drift_check_records_the_flip_rate_against_a_prior_run_when_configured() {
    // Baseline run: the judge agrees with expected_pass on the one
    // calibration task.
    let baseline_out = std::env::temp_dir().join(format!(
        "crucible-judge-drift-baseline-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&baseline_out);
    std::fs::create_dir_all(&baseline_out).expect("create baseline dir");
    let baseline_spec_path = baseline_out.join("agentic-judge-drift.json");
    std::fs::write(&baseline_spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config(); // previous_evidence_path: None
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
    let baseline_client =
        QueuedModelClient::new(vec!["real\nVERDICT: PASS", "agrees\nVERDICT: PASS"]);
    run_agentic_judge_with_client(
        &spec,
        &runner,
        &baseline_spec_path,
        &baseline_out,
        &config,
        &tasks,
        &baseline_client,
    )
    .expect("baseline run succeeds");
    let baseline_evidence_path = baseline_out.join("agentic-judge-run.json");
    assert!(
        evidence_task_verdict(&baseline_evidence_path, "calib-1") == Some(true),
        "baseline judge verdict on calib-1 is PASS"
    );

    // Second run over the *same* probe set (same task id), configured to
    // compare against the baseline evidence — this time the judge's
    // verdict flips to FAIL.
    let current_out = std::env::temp_dir().join(format!(
        "crucible-judge-drift-current-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&current_out);
    std::fs::create_dir_all(&current_out).expect("create current dir");
    let current_spec_path = current_out.join("agentic-judge-drift.json");
    std::fs::write(&current_spec_path, "{}").expect("write placeholder spec path");

    let mut drifted_config = config.clone();
    drifted_config.previous_evidence_path = Some(baseline_evidence_path.clone());
    let drifted_runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: drifted_config.clone(),
            tasks: tasks.clone(),
        },
    };
    let current_client =
        QueuedModelClient::new(vec!["real\nVERDICT: PASS", "disagrees now\nVERDICT: FAIL"]);
    run_agentic_judge_with_client(
        &spec,
        &drifted_runner,
        &current_spec_path,
        &current_out,
        &drifted_config,
        &tasks,
        &current_client,
    )
    .expect("current run succeeds; a locked calibration does not abort");

    let evidence = std::fs::read_to_string(current_out.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(
        evidence["calibration"]["drift_flip_rate"], 1.0,
        "the one shared probe task flipped from PASS to FAIL: {evidence}"
    );
    assert_eq!(evidence["calibration"]["drift_probe_n"], 1);
    assert!(
        evidence["calibration"]["drift_checked_at"]
            .as_i64()
            .is_some(),
        "a drift check that ran stamps a timestamp: {evidence}"
    );
}

#[test]
fn drift_check_is_none_by_default_when_no_previous_evidence_is_configured() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-drift-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-drift-off.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config(); // previous_evidence_path: None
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
    run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
        .expect("agentic judge runs");

    let evidence = std::fs::read_to_string(temp.join("agentic-judge-run.json")).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert!(
        evidence["calibration"]["drift_flip_rate"].is_null(),
        "an unrun drift check reports None, not a fabricated rate: {evidence}"
    );
    assert_eq!(evidence["calibration"]["drift_probe_n"], 0);
    assert!(evidence["calibration"]["drift_checked_at"].is_null());
}

/// Test helper: read a written evidence file's judge verdict (PASS=true,
/// FAIL=false) for one task id.
fn evidence_task_verdict(evidence_path: &Path, task_id: &str) -> Option<bool> {
    let raw = std::fs::read_to_string(evidence_path).unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&raw).unwrap();
    evidence["tasks"].as_array()?.iter().find_map(|task| {
        if task["task_id"].as_str() != Some(task_id) {
            return None;
        }
        match task["verdict"].as_str() {
            Some("pass") => Some(true),
            Some("fail") => Some(false),
            _ => None,
        }
    })
}

#[test]
fn agentic_judge_unknown_verdict_produces_an_inspectable_trace() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-judge-trace-unknown-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-trace-unknown.json");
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

    let trace_path = report
        .artifacts
        .iter()
        .find(|path| path.ends_with("agentic-judge-trace.json"))
        .expect("run artifacts include a trace pointer");
    let trace_json = std::fs::read_to_string(trace_path).expect("read trace artifact");
    let trace: crucible_core::Trace =
        serde_json::from_str(&trace_json).expect("trace parses as crucible_core::Trace");

    assert_eq!(trace.schema_version, crucible_core::TRACE_SCHEMA);
    assert!(
        !trace.steps.is_empty(),
        "a real run leaves a nonempty trace"
    );
    for (index, step) in trace.steps.iter().enumerate() {
        assert_eq!(
            step.sequence, index as u64,
            "steps are ordered by an ascending sequence, gapless from 0"
        );
        assert!(!step.kind.is_empty(), "every step names a kind");
    }

    // The task that got an honest UNKNOWN must be inspectable: a
    // verdict_parsed step labeled for that task, outcome "unknown", and
    // enough detail (the judge's raw output) to see *why* without
    // re-running the judge call.
    let unknown_step = trace
        .steps
        .iter()
        .find(|step| {
            step.kind == "verdict_parsed"
                && step.label == "real-2-ambiguous"
                && step.outcome.as_deref() == Some("unknown")
        })
        .expect("an inspectable verdict_parsed step for the UNKNOWN task");
    let detail_text = unknown_step.detail.to_string();
    assert!(
        detail_text.contains("not enough information"),
        "trace detail carries the judge's raw output for a no-re-run diagnosis: {detail_text}"
    );

    // The failing/ambiguous step is exactly what `failure_steps` surfaces.
    let failures: Vec<&str> = trace
        .failure_steps()
        .map(|step| step.label.as_str())
        .collect();
    assert_eq!(
        failures,
        vec!["real-2-ambiguous"],
        "failure_steps surfaces only the UNKNOWN task's step: {failures:?}"
    );

    // A judge_call step precedes its verdict_parsed step for the same task.
    let call_index = trace
        .steps
        .iter()
        .position(|step| step.kind == "judge_call" && step.label == "real-2-ambiguous")
        .expect("a judge_call step for the UNKNOWN task");
    let verdict_index = trace
        .steps
        .iter()
        .position(|step| step.kind == "verdict_parsed" && step.label == "real-2-ambiguous")
        .expect("a verdict_parsed step for the UNKNOWN task");
    assert!(
        call_index < verdict_index,
        "the call precedes its parsed verdict in trace order"
    );
}

#[test]
fn agentic_judge_passing_run_trace_is_structurally_sound() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-trace-pass-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-trace-pass.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = agentic_judge_spec();
    let config = agentic_judge_config();
    let tasks = vec![AgenticJudgeTask {
        task_id: "real-1".to_string(),
        candidate: "A correct answer.".to_string(),
        rubric: "Must be correct.".to_string(),
        expected_pass: None,
        refuse_on_mismatch: false,
        reference: None,
    }];
    let runner = RunnerSpec {
        kind: RunnerKind::AgenticJudge,
        corpus: CorpusSpec::AgenticJudge {
            config: config.clone(),
            tasks: tasks.clone(),
        },
    };
    let client = QueuedModelClient::new(vec!["real\nVERDICT: PASS"]);

    let report =
        run_agentic_judge_with_client(&spec, &runner, &spec_path, &temp, &config, &tasks, &client)
            .expect("agentic judge runs")
            .report;

    let trace_path = report
        .artifacts
        .iter()
        .find(|path| path.ends_with("agentic-judge-trace.json"))
        .expect("run artifacts include a trace pointer");
    let trace: crucible_core::Trace =
        serde_json::from_str(&std::fs::read_to_string(trace_path).expect("read trace artifact"))
            .expect("trace parses");

    assert!(!trace.steps.is_empty());
    assert_eq!(
        trace.failure_steps().count(),
        0,
        "a clean pass has no failure steps"
    );
    assert!(trace
        .steps
        .iter()
        .any(|step| step.kind == "verdict_parsed" && step.outcome.as_deref() == Some("pass")));
}
