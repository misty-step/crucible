use super::*;
#[test]
fn relative_spec_paths_resolve_from_spec_directory() {
    let spec_path = Path::new("/repo/evals/pr-review-key-recall-v0.json");
    let resolved = resolve_spec_path(spec_path, "../../daedalus/arenas/pr-review-v0");
    assert_eq!(
        resolved,
        Path::new("/repo/evals/../../daedalus/arenas/pr-review-v0")
    );
}

#[test]
fn daedalus_paths_resolve_to_threshold_alias_when_that_checkout_exists() {
    let root = std::env::temp_dir().join(format!("crucible-daedalus-alias-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let spec_dir = root.join("crucible/evals");
    let threshold_arena = root.join("threshold/arenas/pr-review-v0");
    std::fs::create_dir_all(&spec_dir).expect("create spec dir");
    std::fs::create_dir_all(&threshold_arena).expect("create threshold arena dir");
    let spec_path = spec_dir.join("pr-review-key-recall-v0.json");

    let resolved = resolve_spec_path_with_alias(&spec_path, "../../daedalus/arenas/pr-review-v0");

    assert_eq!(
        resolved.path,
        std::fs::canonicalize(&threshold_arena).expect("canonical threshold arena")
    );
    assert_eq!(resolved.alias, Some("daedalus_to_threshold"));
}

#[test]
fn prompt_model_override_updates_the_effective_config_only() {
    let config = PromptModelConfig {
        provider: ModelProvider::OpenRouter,
        model: "openrouter/auto".to_string(),
        system_prompt: "Answer exactly.".to_string(),
        credential_env: "OPENROUTER_API_KEY".to_string(),
        max_output_units: Some(8),
        temperature: Some(0),
        harness: None,
        tool_allowlist: Vec::new(),
        request_timeout_seconds: None,
        prompt_variants: Vec::new(),
    };

    let effective =
        prompt_config_with_overrides(&config, &RunOptions::with_prompt_model("test/model"));

    assert_eq!(config.model, "openrouter/auto");
    assert_eq!(effective.model, "test/model");
    assert_eq!(effective.system_prompt, config.system_prompt);
}

#[test]
fn model_override_refuses_non_prompt_runners() {
    let temp = std::env::temp_dir().join(format!("crucible-model-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("key-recall.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
    let spec = EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: "key-recall".to_string(),
        title: None,
        context: None,
        task: "key-recall".to_string(),
        inputs: String::new(),
        outputs: String::new(),
        fixtures: Vec::new(),
        graders: crucible_core::GraderManifest {
            graders: vec![crucible_core::Grader {
                id: "expected_key_match".to_string(),
                kind: GraderKind::Deterministic,
            }],
        },
        baselines: Vec::new(),
        aggregation: AggregationMethod::Proportion,
        uncertainty: crucible_core::UncertaintyRule::default(),
        decision: String::new(),
        min_effect_of_interest: None,
        runner: None,
    };
    let runner = RunnerSpec {
        kind: RunnerKind::KeyRecall,
        corpus: CorpusSpec::DaedalusTrials {
            arena_dir: "arena".to_string(),
            trials_jsonl: "trials.jsonl".to_string(),
            candidate_id: "probe".to_string(),
            tasks: Vec::new(),
        },
    };

    let err = run_runner(
        &spec,
        &runner,
        &spec_path,
        &temp,
        &RunOptions::with_prompt_model("test/model"),
    )
    .expect_err("model override must not be ignored by key_recall");

    assert!(
        err.to_string().contains("prompt_benchmark"),
        "error names the constrained runner kind: {err}"
    );
}
#[test]
fn agentic_judge_requires_a_declared_agentic_grader() {
    let temp =
        std::env::temp_dir().join(format!("crucible-judge-no-grader-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("agentic-judge-no-grader.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let mut spec = agentic_judge_spec();
    spec.graders = crucible_core::GraderManifest::default();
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
        corpus: CorpusSpec::AgenticJudge { config, tasks },
    };

    let err = run_runner(&spec, &runner, &spec_path, &temp, &RunOptions::default())
        .expect_err("a spec without a declared Agentic grader must refuse to run");
    assert!(
        err.to_string().contains("requires an Agentic grader"),
        "error names the missing grader declaration: {err}"
    );
}

#[test]
fn parse_judge_verdict_reads_the_final_line_reasoning_first() {
    assert_eq!(
        parse_judge_verdict("The candidate is correct.\nVERDICT: PASS").unwrap(),
        JudgeVerdict::Pass
    );
    assert_eq!(
        parse_judge_verdict("The candidate misses the rubric.\nVERDICT: FAIL").unwrap(),
        JudgeVerdict::Fail
    );
    assert!(parse_judge_verdict("no verdict here").is_err());
    assert!(parse_judge_verdict("VERDICT: PASS and also VERDICT: FAIL").is_err());
}

#[test]
fn parse_judge_verdict_rejects_the_old_verdict_first_format() {
    // Pre-2026-07-06 format: the tag came first, reasoning after. The
    // reasoning-first protocol requires the tag as the FINAL line, so a
    // response shaped like the old protocol must be rejected, not
    // silently accepted from wherever the tag happens to sit.
    let err = parse_judge_verdict("VERDICT: PASS\nThe answer is correct.").unwrap_err();
    assert!(
        err.to_string().contains("final line"),
        "error names the final-line requirement: {err}"
    );
}

#[test]
fn parse_judge_verdict_takes_the_last_tag_ignoring_earlier_mentions() {
    // Reasoning that mentions "VERDICT: FAIL" in passing (e.g. weighing
    // it and then rejecting it) must not create ambiguity — only the
    // tag on the true final line counts.
    let output = "A stricter reading might suggest VERDICT: FAIL, but on balance the candidate meets the rubric.\nVERDICT: PASS";
    assert_eq!(parse_judge_verdict(output).unwrap(), JudgeVerdict::Pass);
}

#[test]
fn parse_judge_verdict_accepts_an_explicit_unknown() {
    assert_eq!(
        parse_judge_verdict("not enough information to decide\nVERDICT: UNKNOWN").unwrap(),
        JudgeVerdict::Unknown
    );
    assert!(
        parse_judge_verdict("VERDICT: PASS and also VERDICT: UNKNOWN").is_err(),
        "UNKNOWN alongside another tag on the final line is still ambiguous, not a silent fallback"
    );
    assert!(parse_judge_verdict("VERDICT: FAIL and also VERDICT: UNKNOWN").is_err());
}

#[test]
fn parse_judge_verdict_refuses_an_empty_response() {
    assert!(parse_judge_verdict("").is_err());
    assert!(parse_judge_verdict("   \n  \n").is_err());
}
