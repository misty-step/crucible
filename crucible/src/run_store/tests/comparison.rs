use super::*;

#[test]
fn resolve_power_reports_signal_diagnosis_regardless_of_resolution_ratio() {
    // b=1, c=9 (n=10): exact binomial p ~= 0.0215 < 0.05 -> Signal.
    let outcome = mcnemar_outcome(1, 9, 0.05);
    assert_eq!(outcome.verdict, DeltaVerdict::Signal);
    let resolution = resolve_power(&outcome, 10, 0.05);
    assert_eq!(resolution.diagnosis, "signal");
}

#[test]
fn resolve_power_distinguishes_no_effect_from_underpowered_at_the_same_alpha() {
    // Two InsideNoiseFloor comparisons at the same alpha, but one was
    // adequately powered for the effect it showed (q >= 1: "no_effect")
    // and the other was not (q < 1: "underpowered") — the exact
    // distinction acceptance criterion 4 requires.

    // b=0, c=5, n=10: chi2-path p ~= 0.0625 > 0.05 -> InsideNoiseFloor,
    // but required_n_paired(0, 5, 10) == 8 <= 10, so q = 10/8 = 1.25.
    let adequately_powered = mcnemar_outcome(0, 5, 0.05);
    assert_eq!(adequately_powered.verdict, DeltaVerdict::InsideNoiseFloor);
    let resolution = resolve_power(&adequately_powered, 10, 0.05);
    assert_eq!(resolution.required_n, Some(8));
    let q = resolution
        .resolution_ratio
        .expect("resolution ratio is defined");
    assert!(q >= 1.0, "q = {q}");
    assert_eq!(resolution.diagnosis, "no_effect");

    // b=3, c=7, n=10: p ~= 0.34 > 0.05 -> InsideNoiseFloor, but
    // required_n_paired(3, 7, 10) == 42 > 10, so q = 10/42 ~= 0.24.
    let underpowered = mcnemar_outcome(3, 7, 0.05);
    assert_eq!(underpowered.verdict, DeltaVerdict::InsideNoiseFloor);
    let resolution = resolve_power(&underpowered, 10, 0.05);
    assert_eq!(resolution.required_n, Some(42));
    let q = resolution
        .resolution_ratio
        .expect("resolution ratio is defined");
    assert!(q < 1.0, "q = {q}");
    assert_eq!(resolution.diagnosis, "underpowered");
}

#[test]
fn resolve_power_reports_no_discordance_when_every_pair_concords() {
    let outcome = mcnemar_outcome(0, 0, 0.05);
    assert_eq!(outcome.verdict, DeltaVerdict::InsideNoiseFloor);
    let resolution = resolve_power(&outcome, 20, 0.05);
    assert_eq!(resolution.resolution_ratio, None);
    assert_eq!(resolution.required_n, None);
    assert_eq!(resolution.minimum_detectable_effect, None);
    assert_eq!(resolution.diagnosis, "no_discordance");
}

#[test]
fn resolve_power_reports_no_effect_for_a_balanced_tie() {
    // b = c = 5: a real, measured, perfectly balanced discordance —
    // McNemar's own strongest "no evidence of a difference" case, not a
    // sign of too little data (MDE is still well-defined here).
    let outcome = mcnemar_outcome(5, 5, 0.05);
    assert_eq!(outcome.verdict, DeltaVerdict::InsideNoiseFloor);
    let resolution = resolve_power(&outcome, 20, 0.05);
    assert_eq!(resolution.resolution_ratio, None);
    assert_eq!(resolution.required_n, None);
    assert!(resolution.minimum_detectable_effect.is_some());
    assert_eq!(resolution.diagnosis, "no_effect");
}

#[test]
fn resolve_power_uses_the_fixed_target_power_and_the_caller_alpha() {
    let outcome = mcnemar_outcome(1, 9, 0.01);
    let resolution = resolve_power(&outcome, 10, 0.01);
    assert_eq!(resolution.alpha, 0.01);
    assert_eq!(resolution.power, RESOLUTION_TARGET_POWER);
}

#[test]
fn compare_configs_warns_on_response_model_drift_for_the_same_requested_slug() {
    let root = temp_dir("compare-drift");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
    )
    .expect("persist temp=0 run");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 1, "provider/model-a-2025"),
    )
    .expect("persist temp=1 run");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 2);
    let config_a = list
        .runs
        .iter()
        .find(|run| run.response_model.as_deref() == Some("provider/model-a-2024"))
        .expect("2024 run")
        .config_id
        .clone();
    let config_b = list
        .runs
        .iter()
        .find(|run| run.response_model.as_deref() == Some("provider/model-a-2025"))
        .expect("2025 run")
        .config_id
        .clone();

    let comparison = compare_configs(&db, "prompt-smoke-v0", &config_a, &config_b, 0.05, false)
        .expect("compare configs");
    let warning = comparison
        .response_model_drift_warning
        .expect("both sides requested test/model-a but saw different response models");
    assert!(warning.contains("test/model-a"), "{warning}");
}

#[test]
fn compare_configs_does_not_warn_when_the_requested_models_genuinely_differ() {
    // "test/model-a" vs "test/model-b" is an intentional comparison of
    // two different models -- not drift, even if their response models
    // also differ (they always will, being different models).
    let root = temp_dir("compare-no-drift-different-models");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-a", 0, "provider/model-a-2024"),
    )
    .expect("persist left run");
    persist_report(
        &db,
        &prompt_report_with_response_model(&root, "test/model-b", 0, "provider/model-b-2024"),
    )
    .expect("persist right run");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert!(
        comparison.response_model_drift_warning.is_none(),
        "comparing two genuinely different requested models is not drift"
    );
}

#[test]
fn compare_configs_labels_model_delta_when_only_model_differs() {
    let root = temp_dir("attrib-model-delta");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.attribution, "model_delta");
    assert!(comparison.attribution_note.is_none());
}

#[test]
fn compare_configs_labels_prompt_delta_when_only_system_prompt_differs() {
    let root = temp_dir("attrib-prompt-delta");
    let db = root.join("runs.sqlite");
    let left = prompt_report(&root, "test/model", false);
    set_system_prompt_hash(&left, "fnv1a64:skill-off");
    persist_report(&db, &left).expect("persist prompt-off run");
    let right_root = temp_dir("attrib-prompt-delta-right");
    let right = prompt_report(&right_root, "test/model", true);
    set_system_prompt_hash(&right, "fnv1a64:skill-on");
    persist_report(&db, &right).expect("persist prompt-on run");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list prompt variant runs");
    assert_eq!(list.runs.len(), 2);
    let mut configs: Vec<String> = list.runs.iter().map(|run| run.config_id.clone()).collect();
    configs.sort();
    assert_ne!(configs[0], configs[1]);
    assert!(configs[0].contains(":prompt="));
    let comparison = compare_configs(&db, "prompt-smoke-v0", &configs[0], &configs[1], 0.05, true)
        .expect("compare prompt variants");
    assert_eq!(comparison.attribution, "prompt_delta");
    assert!(comparison.attribution_note.is_none());
    assert!(comparison.paired.is_some(), "shared task rows stay paired");
}

#[test]
fn compare_configs_ignores_tracked_results_for_paired_outcomes() {
    let root = temp_dir("compare-tracked-nonscoring");
    let db = root.join("runs.sqlite");
    let left = prompt_report(&root, "test/model-a", true);
    add_tracked_result(&left, "style", false);
    persist_report(&db, &left).expect("persist left");
    let right = prompt_report(&root, "test/model-b", true);
    add_tracked_result(&right, "style", true);
    persist_report(&db, &right).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.left.successes, 1);
    assert_eq!(comparison.right.successes, 1);
    assert_eq!(comparison.delta_point, Some(0.0));
    let paired = comparison.paired.expect("shared gate task is paired");
    assert_eq!(paired.b, 0);
    assert_eq!(paired.c, 0);
}

#[test]
fn compare_configs_labels_harness_delta_when_only_harness_differs() {
    let root = temp_dir("attrib-harness-delta");
    let db = root.join("runs.sqlite");
    let left = prompt_report(&root, "test/model-a", false);
    set_harness_and_tools(&left, "claude-code", &[]);
    persist_report(&db, &left).expect("persist left");

    let right_root = temp_dir("attrib-harness-delta-right");
    let mut right = prompt_report(&right_root, "test/model-a", true);
    right.output_dir = right_root.join("second").display().to_string();
    set_harness_and_tools(&right, "codex", &[]);
    persist_report(&db, &right).expect("persist right");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("prompt-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    let config_left = list
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("claude-code"))
        .expect("left run")
        .config_id
        .clone();
    let config_right = list
        .runs
        .iter()
        .find(|run| run.harness.as_deref() == Some("codex"))
        .expect("right run")
        .config_id
        .clone();

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        &config_left,
        &config_right,
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.attribution, "harness_delta");
    assert!(comparison.attribution_note.is_none());
}

#[test]
fn compare_configs_labels_config_delta_when_model_and_harness_both_differ() {
    let root = temp_dir("attrib-config-delta");
    let db = root.join("runs.sqlite");
    let left = prompt_report(&root, "test/model-a", false);
    set_harness_and_tools(&left, "claude-code", &[]);
    persist_report(&db, &left).expect("persist left");
    let right = prompt_report(&root, "test/model-b", true);
    set_harness_and_tools(&right, "codex", &[]);
    persist_report(&db, &right).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.attribution, "config_delta");
    let note = comparison
        .attribution_note
        .expect("config_delta carries a note explaining which axes differed");
    assert!(note.contains("model"), "{note}");
    assert!(note.contains("harness"), "{note}");
}

#[test]
fn compare_configs_refuses_a_multi_axis_comparison_under_strict_mode() {
    let root = temp_dir("attrib-strict-refuse");
    let db = root.join("runs.sqlite");
    let left = prompt_report(&root, "test/model-a", false);
    set_harness_and_tools(&left, "claude-code", &[]);
    persist_report(&db, &left).expect("persist left");
    let right = prompt_report(&root, "test/model-b", true);
    set_harness_and_tools(&right, "codex", &[]);
    persist_report(&db, &right).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        true,
    )
    .expect("compare configs");
    assert_eq!(comparison.comparison_kind, "attribution_refused");
    assert_eq!(comparison.attribution, "config_delta");
    assert!(
        comparison.paired.is_none(),
        "a strict-refused comparison must not carry a paired verdict a findings journal \
             could read as a signal"
    );
    assert!(comparison.resolution.is_none());
    assert_eq!(comparison.common_tasks, 0);
}

#[test]
fn compare_configs_does_not_refuse_a_single_axis_comparison_under_strict_mode() {
    // Strict mode only refuses the unattributable (config_delta) case --
    // a clean model_delta or harness_delta comparison is exactly the
    // kind of comparison compare exists to make, strict or not.
    let root = temp_dir("attrib-strict-allow");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        true,
    )
    .expect("compare configs");
    assert_eq!(comparison.attribution, "model_delta");
    assert_ne!(comparison.comparison_kind, "attribution_refused");
    assert!(comparison.paired.is_some());
}

#[test]
fn compare_configs_warns_on_resource_envelope_mismatch() {
    let root = temp_dir("envelope-mismatch");
    let db = root.join("runs.sqlite");
    // Distinct agents so the two runs land under distinct config_ids --
    // otherwise the second `latest_for_config` query would just re-fetch
    // the first run's own row and trivially "match" its own envelope.
    persist_report(
            &db,
            &harbor_report_with_envelope(
                &root,
                "claude-code",
                "crucible-smoke",
                false,
                Some(serde_json::json!({"cpu_millicores": 2000, "memory_mb": 4096, "headroom_percent": 50})),
            ),
        )
        .expect("persist left");
    let right_root = temp_dir("envelope-mismatch-right");
    persist_report(
            &db,
            &harbor_report_with_envelope(
                &right_root,
                "codex",
                "crucible-smoke",
                true,
                Some(serde_json::json!({"cpu_millicores": 500, "memory_mb": 1024, "headroom_percent": 90})),
            ),
        )
        .expect("persist right");

    let list = list_runs(
        &db,
        RunListFilter {
            benchmark: Some("harbor-smoke-v0"),
            ..Default::default()
        },
    )
    .expect("list runs");
    assert_eq!(list.runs.len(), 2);
    let config_left = list.runs[0].config_id.clone();
    let config_right = list.runs[1].config_id.clone();

    let comparison = compare_configs(
        &db,
        "harbor-smoke-v0",
        &config_left,
        &config_right,
        0.05,
        false,
    )
    .expect("compare configs");
    let caveat = comparison
        .resource_envelope_caveat
        .expect("mismatched declared envelopes must caveat");
    assert!(caveat.contains("6"), "{caveat}");
}

#[test]
fn compare_configs_caveats_a_small_delta_with_no_declared_envelope() {
    let root = temp_dir("envelope-undeclared-small-delta");
    let db = root.join("runs.sqlite");
    // Both runs pass (point=1.0 each) -- delta_point = 0.0, well under 3pp.
    persist_report(
        &db,
        &harbor_report_with_envelope(&root, "oracle", "crucible-smoke", true, None),
    )
    .expect("persist left");
    let right_root = temp_dir("envelope-undeclared-small-delta-right");
    persist_report(
        &db,
        &harbor_report_with_envelope(&right_root, "claude-code", "crucible-smoke", true, None),
    )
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
    let caveat = comparison
        .resource_envelope_caveat
        .expect("an undeclared envelope with a small delta must caveat");
    assert!(
        caveat.contains("6pp") || caveat.contains("6 percentage"),
        "{caveat}"
    );
}

#[test]
fn compare_configs_is_silent_on_envelope_when_delta_is_large_and_undeclared() {
    let root = temp_dir("envelope-undeclared-large-delta");
    let db = root.join("runs.sqlite");
    persist_report(
        &db,
        &harbor_report_with_envelope(&root, "oracle", "crucible-smoke", false, None),
    )
    .expect("persist left");
    let right_root = temp_dir("envelope-undeclared-large-delta-right");
    persist_report(
        &db,
        &harbor_report_with_envelope(&right_root, "claude-code", "crucible-smoke", true, None),
    )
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
    assert!(
        comparison.resource_envelope_caveat.is_none(),
        "a large delta (1.0) swamps any plausible infra-noise explanation"
    );
}

#[test]
fn compare_configs_is_silent_on_envelope_for_non_env_backed_comparisons() {
    let root = temp_dir("envelope-not-applicable");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", true)).expect("persist left");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert!(
        comparison.resource_envelope_caveat.is_none(),
        "the resource-envelope axis only applies to env-backed (harbor_task) comparisons"
    );
}

#[test]
fn compare_configs_uses_continuous_key_recall_delta() {
    let root = temp_dir("key-recall-comparison");
    let db = root.join("runs.sqlite");
    let left = pass_k_report(&root, "candidate-a", "arena-v1", "sha256:same", 2, false);
    let right = pass_k_report(&root, "candidate-b", "arena-v1", "sha256:same", 2, true);
    persist_report(&db, &left).expect("persist left key-recall run");
    persist_report(&db, &right).expect("persist right key-recall run");
    let left_config = pass_k_config_id("review-arena", "arena-v1", "sha256:same", "candidate-a")
        .expect("compute left config identity");
    let right_config = pass_k_config_id("review-arena", "arena-v1", "sha256:same", "candidate-b")
        .expect("compute right config identity");
    let comparison = compare_configs(
        &db,
        "key-recall-v0",
        &left_config,
        &right_config,
        0.05,
        false,
    )
    .expect("compare key-recall runs");
    assert_eq!(comparison.delta_point, Some(1.0));
    assert_eq!(comparison.comparison_kind, "key_recall_descriptive_delta");
    assert!(comparison.paired.is_none());
    assert!(comparison.resolution.is_none());
    assert!(comparison.note.contains("pr_review_key_recall"));
}

#[test]
fn compares_latest_runs_by_model_as_a_paired_mcnemar_delta() {
    // Both fixtures use the fixed task id "exact", so the two runs share a
    // task and the comparison pairs on it instead of falling back.
    let root = temp_dir("compare");
    let db = root.join("runs.sqlite");
    persist_report(&db, &prompt_report(&root, "test/model-a", false)).expect("persist left");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");
    assert_eq!(comparison.left.model.as_deref(), Some("test/model-a"));
    assert_eq!(comparison.right.model.as_deref(), Some("test/model-b"));
    assert_eq!(comparison.delta_point, Some(1.0));
    assert_eq!(comparison.comparison_kind, "paired_mcnemar");
    assert_eq!(comparison.common_tasks, 1);
    let paired = comparison.paired.expect("paired outcome present");
    // left failed & right passed on the one shared task: b = 0, c = 1.
    assert_eq!(paired.b, 0);
    assert_eq!(paired.c, 1);
    assert_eq!(
        paired.verdict,
        crucible_core::DeltaVerdict::InsideNoiseFloor,
        "a single discordant pair cannot clear any reasonable noise floor"
    );
    assert_eq!(comparison.class_breakdowns.len(), 1);
    let class = &comparison.class_breakdowns[0];
    assert_eq!(class.class, "format_adherence");
    assert_eq!(class.left_successes, 0);
    assert_eq!(class.left_n, 1);
    assert_eq!(class.right_successes, 1);
    assert_eq!(class.right_n, 1);
    assert!(class.paired.is_some());
}

#[test]
fn compares_prompt_runs_by_class_breakdown() {
    let root = temp_dir("compare-by-class");
    let db = root.join("runs.sqlite");

    let left = prompt_report(&root, "test/model-a", false);
    let right = prompt_report(&root, "test/model-b", true);
    let left_path = Path::new(&left.evals[0].artifacts[1]);
    let right_path = Path::new(&right.evals[0].artifacts[1]);
    for (path, code_passed, logic_passed) in [(left_path, false, true), (right_path, true, true)] {
        let mut evidence: Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("read evidence"))
                .expect("evidence is JSON");
        evidence["tasks"] = serde_json::json!([
            {
                "task_id": "code-1",
                "class": "code_output",
                "prompt_hash": "fnv1a64:code-prompt",
                "rubric_hash": "fnv1a64:code-rubric",
                "passed": code_passed,
                "output": "code",
                "latency_ms": 1,
                "requested_model": "test/model",
                "response_model": "test/model"
            },
            {
                "task_id": "logic-1",
                "class": "arithmetic_logic",
                "prompt_hash": "fnv1a64:logic-prompt",
                "rubric_hash": "fnv1a64:logic-rubric",
                "passed": logic_passed,
                "output": "42",
                "latency_ms": 1,
                "requested_model": "test/model",
                "response_model": "test/model"
            }
        ]);
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&evidence).unwrap()),
        )
        .expect("rewrite evidence");
    }

    persist_report(&db, &left).expect("persist left");
    persist_report(&db, &right).expect("persist right");
    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
        0.05,
        false,
    )
    .expect("compare configs");

    assert_eq!(comparison.class_breakdowns.len(), 2);
    let by_class: HashMap<&str, &ClassComparison> = comparison
        .class_breakdowns
        .iter()
        .map(|row| (row.class.as_str(), row))
        .collect();
    let code = by_class["code_output"];
    assert_eq!(code.left_successes, 0);
    assert_eq!(code.left_n, 1);
    assert_eq!(code.right_successes, 1);
    assert_eq!(code.right_n, 1);
    assert_eq!(code.delta_point, Some(1.0));
    assert_eq!(code.common_tasks, 1);
    assert!(code.paired.is_some());

    let logic = by_class["arithmetic_logic"];
    assert_eq!(logic.left_successes, 1);
    assert_eq!(logic.right_successes, 1);
    assert_eq!(logic.delta_point, Some(0.0));
}

#[test]
fn compares_latest_runs_without_shared_tasks_falls_back_to_unpaired_delta() {
    let root = temp_dir("compare-unpaired");
    let db = root.join("runs.sqlite");

    let left = prompt_report(&root, "test/model-a", false);
    let left_evidence_path = Path::new(&left.evals[0].artifacts[1]);
    let mut left_evidence: Value = serde_json::from_str(
        &std::fs::read_to_string(left_evidence_path).expect("read left evidence"),
    )
    .expect("left evidence is JSON");
    left_evidence["tasks"][0]["task_id"] = serde_json::json!("left-only");
    std::fs::write(
        left_evidence_path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&left_evidence).unwrap()
        ),
    )
    .expect("rewrite left evidence with a distinct task id");
    persist_report(&db, &left).expect("persist left");
    persist_report(&db, &prompt_report(&root, "test/model-b", true)).expect("persist right");

    let comparison = compare_configs(
        &db,
        "prompt-smoke-v0",
        "test/model-a",
        "test/model-b",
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
