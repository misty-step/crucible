use super::*;
struct FakeModelClient {
    output: &'static str,
}

impl ModelClient for FakeModelClient {
    fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
        Ok(ModelResponse {
            output: self.output.to_string(),
            response_id: Some(format!("fake:{}", request.model)),
            response_model: Some(request.model.to_string()),
            input_units: Some(7),
            output_units: Some(3),
            total_units: Some(10),
            cost_usd: Some(0.0),
        })
    }
}
#[test]
fn null_chat_content_is_an_empty_answer_not_a_run_abort() {
    assert_eq!(
        chat_content_to_string(serde_json::Value::Null),
        Some(String::new()),
        "a model that returns no final content should fail the exact task, not abort the run"
    );
}
#[test]
fn prompt_benchmark_runner_records_model_output_and_scores_rubric() {
    let temp = std::env::temp_dir().join(format!("crucible-prompt-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("prompt-smoke.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
    let spec = EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: "prompt-smoke".to_string(),
        title: None,
        context: None,
        task: "prompt-smoke".to_string(),
        inputs: String::new(),
        outputs: String::new(),
        fixtures: Vec::new(),
        graders: crucible_core::GraderManifest::default(),
        baselines: Vec::new(),
        aggregation: AggregationMethod::Proportion,
        uncertainty: crucible_core::UncertaintyRule::default(),
        decision: String::new(),
        min_effect_of_interest: None,
        runner: None,
    };
    let runner = RunnerSpec {
        kind: RunnerKind::PromptBenchmark,
        corpus: CorpusSpec::PromptBenchmark {
            config: PromptModelConfig {
                provider: ModelProvider::OpenRouter,
                model: "test/model".to_string(),
                system_prompt: "Answer exactly.".to_string(),
                credential_env: "OPENROUTER_API_KEY".to_string(),
                max_output_units: Some(8),
                temperature: Some(0),
                harness: Some("claude-code".to_string()),
                tool_allowlist: vec!["bash".to_string(), "web_search".to_string()],
                request_timeout_seconds: None,
                prompt_variants: vec![crucible_core::PromptVariant {
                    id: "skill_on".to_string(),
                    system_prompt: "Use the skill.".to_string(),
                }],
            },
            tasks: vec![PromptBenchmarkTask {
                task_id: "exact".to_string(),
                class: Some("format_adherence".to_string()),
                summary: None,
                context_file: None,
                prompt: "Reply with exactly: crucible-smoke".to_string(),
                expectation: PromptExpectation::Exact {
                    value: "crucible-smoke".to_string(),
                },
                tracked: vec![crucible_core::TrackedCheck {
                    id: "mentions-tracked-marker".to_string(),
                    expectation: PromptExpectation::Contains {
                        value: "tracked-marker".to_string(),
                    },
                }],
            }],
        },
    };

    let report = run_prompt_benchmark_with_client(
        &spec,
        &spec_path,
        &temp,
        match &runner.corpus {
            CorpusSpec::PromptBenchmark { config, .. } => config,
            _ => unreachable!(),
        },
        match &runner.corpus {
            CorpusSpec::PromptBenchmark { tasks, .. } => tasks,
            _ => unreachable!(),
        },
        &FakeModelClient {
            output: "crucible-smoke",
        },
        Some("skill_on"),
    )
    .expect("prompt benchmark runs")
    .report;

    assert_eq!(report.score.metric, "prompt_rubric_pass_rate");
    assert_eq!(report.score.successes, 1);
    assert_eq!(report.score.n, 1);
    let expected_score = wilson_score("prompt_rubric_pass_rate", 1, 1);
    assert_eq!(report.score.point, expected_score.point);
    assert_eq!(report.score.lower, expected_score.lower);
    assert_eq!(report.score.upper, expected_score.upper);
    assert_eq!(report.score.confidence, expected_score.confidence);
    let evidence =
        std::fs::read_to_string(temp.join("prompt-run.json")).expect("prompt evidence is written");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(
        evidence["schema_version"],
        "crucible.prompt_run_evidence.v1"
    );
    assert_eq!(evidence["tasks"][0]["output"], "crucible-smoke");
    assert_eq!(evidence["tasks"][0]["passed"], true);
    assert_eq!(
        evidence["tasks"][0]["tracked_results"],
        serde_json::json!([{ "id": "mentions-tracked-marker", "passed": false }]),
        "tracked outcomes are recorded separately from the gate verdict"
    );
    assert_eq!(evidence["tasks"][0]["class"], "format_adherence");
    assert_eq!(evidence["tasks"][0]["total_tokens"], 10);
    assert_eq!(evidence["max_output_units"], 8);
    assert_eq!(evidence["prompt_variant"], "skill_on");
    assert_eq!(
        evidence["harness"], "claude-code",
        "the config's harness identity flows through to evidence: {evidence}"
    );
    assert_eq!(
        evidence["tool_allowlist"],
        serde_json::json!(["bash", "web_search"]),
        "the config's tool allowlist flows through to evidence: {evidence}"
    );
}

/// A model client that proves calls actually overlap in time: it counts
/// in-flight calls, records the high-water mark, then sleeps briefly
/// before answering. Every implementor field is an atomic, so this is
/// `Sync` without any interior-mutability trickery — safe to share across
/// worker threads the way the real `OpenRouterClient` is.
struct ConcurrencyProbeClient {
    in_flight: std::sync::atomic::AtomicUsize,
    max_in_flight: std::sync::atomic::AtomicUsize,
    call_delay: Duration,
    output: &'static str,
}

impl ConcurrencyProbeClient {
    fn new(call_delay: Duration, output: &'static str) -> Self {
        Self {
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            max_in_flight: std::sync::atomic::AtomicUsize::new(0),
            call_delay,
            output,
        }
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl ModelClient for ConcurrencyProbeClient {
    fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
        use std::sync::atomic::Ordering;
        let now_in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight
            .fetch_max(now_in_flight, Ordering::SeqCst);
        thread::sleep(self.call_delay);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(ModelResponse {
            output: self.output.to_string(),
            response_id: Some(format!("probe:{}", request.model)),
            response_model: Some(request.model.to_string()),
            input_units: Some(1),
            output_units: Some(1),
            total_units: Some(2),
            cost_usd: Some(0.0),
        })
    }
}

fn prompt_benchmark_task(task_id: &str) -> PromptBenchmarkTask {
    PromptBenchmarkTask {
        task_id: task_id.to_string(),
        class: None,
        summary: None,
        context_file: None,
        prompt: format!("Reply with exactly: probe-ok ({task_id})"),
        expectation: PromptExpectation::Exact {
            value: "probe-ok".to_string(),
        },
        tracked: Vec::new(),
    }
}

#[test]
fn prompt_benchmark_runs_task_model_calls_with_bounded_concurrency() {
    let temp = std::env::temp_dir().join(format!(
        "crucible-prompt-concurrency-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("prompt-concurrency.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");

    let spec = EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: "prompt-concurrency".to_string(),
        title: None,
        context: None,
        task: "prompt-concurrency".to_string(),
        inputs: String::new(),
        outputs: String::new(),
        fixtures: Vec::new(),
        graders: crucible_core::GraderManifest::default(),
        baselines: Vec::new(),
        aggregation: AggregationMethod::Proportion,
        uncertainty: crucible_core::UncertaintyRule::default(),
        decision: String::new(),
        min_effect_of_interest: None,
        runner: None,
    };
    let task_ids = ["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"];
    let tasks: Vec<PromptBenchmarkTask> = task_ids
        .iter()
        .map(|id| prompt_benchmark_task(id))
        .collect();
    let config = PromptModelConfig {
        provider: ModelProvider::OpenRouter,
        model: "test/model".to_string(),
        system_prompt: "Answer exactly.".to_string(),
        credential_env: "OPENROUTER_API_KEY".to_string(),
        max_output_units: Some(8),
        temperature: Some(0),
        harness: None,
        tool_allowlist: Vec::new(),
        request_timeout_seconds: None,
        prompt_variants: Vec::new(),
    };

    // 8 tasks * 40ms each: fully sequential takes >= 320ms; bounded
    // concurrency (width > 1) should clear well under that.
    let client = ConcurrencyProbeClient::new(Duration::from_millis(40), "probe-ok");
    let started = Instant::now();
    let report =
        run_prompt_benchmark_with_client(&spec, &spec_path, &temp, &config, &tasks, &client, None)
            .expect("prompt benchmark runs concurrently")
            .report;
    let elapsed = started.elapsed();

    assert_eq!(
        report.score.successes, 8,
        "every task's fixed output passes"
    );
    assert_eq!(report.score.n, 8);
    assert!(
        client.max_in_flight() >= 2,
        "expected overlapping in-flight calls, saw a high-water mark of {}",
        client.max_in_flight()
    );
    assert!(
        elapsed < Duration::from_millis(250),
        "8 tasks at 40ms each ran in {elapsed:?}; sequential execution would take >= 320ms, \
             bounded concurrency should clear this well under 250ms"
    );

    let evidence =
        std::fs::read_to_string(temp.join("prompt-run.json")).expect("prompt evidence is written");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    let evidence_tasks = evidence["tasks"].as_array().unwrap();
    assert_eq!(evidence_tasks.len(), 8);
    // Task order in the persisted evidence matches input order regardless
    // of which worker thread finished first.
    let ids: Vec<&str> = evidence_tasks
        .iter()
        .map(|task| task["task_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, task_ids.to_vec());
}

#[test]
fn prompt_benchmark_prepends_context_file_when_declared() {
    let temp = std::env::temp_dir().join(format!("crucible-prompt-context-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("prompt-context.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
    std::fs::write(temp.join("doc.txt"), "The hidden code is XQ-17.").expect("write context");
    let task = PromptBenchmarkTask {
        task_id: "ctx".to_string(),
        class: Some("long_context_extraction".to_string()),
        summary: None,
        context_file: Some("doc.txt".to_string()),
        prompt: "Return the hidden code.".to_string(),
        expectation: PromptExpectation::Exact {
            value: "XQ-17".to_string(),
        },
        tracked: Vec::new(),
    };

    let prompt = prompt_text_for_task(&spec_path, &task).expect("context prompt builds");

    assert!(prompt.contains("The hidden code is XQ-17."), "{prompt}");
    assert!(prompt.contains("Return the hidden code."), "{prompt}");
}

#[test]
fn prompt_run_options_override_the_runner_bundle_fields() {
    let config = PromptModelConfig {
        provider: ModelProvider::OpenRouter,
        model: "test/model-a".to_string(),
        system_prompt: "Answer exactly.".to_string(),
        credential_env: "OPENROUTER_API_KEY".to_string(),
        max_output_units: Some(8),
        temperature: Some(0),
        harness: Some("claude-code".to_string()),
        tool_allowlist: vec!["bash".to_string()],
        request_timeout_seconds: None,
        prompt_variants: Vec::new(),
    };
    let options = RunOptions {
        prompt_model: Some("test/model-b".to_string()),
        prompt_system_prompt: Some("Use terse answers.".to_string()),
        prompt_max_output_units: Some(32),
        prompt_temperature: Some(1),
        prompt_variant: None,
    };

    let effective = prompt_config_with_overrides(&config, &options);

    assert_eq!(effective.model, "test/model-b");
    assert_eq!(effective.system_prompt, "Use terse answers.");
    assert_eq!(effective.max_output_units, Some(32));
    assert_eq!(effective.temperature, Some(1));
    assert_eq!(
        effective.harness,
        Some("claude-code".to_string()),
        "harness identity is not one of the overridable fields; it survives untouched"
    );
    assert_eq!(
        effective.tool_allowlist,
        vec!["bash".to_string()],
        "tool allowlist is not one of the overridable fields; it survives untouched"
    );
}

#[test]
fn prompt_expectation_case_insensitive_contains_ignores_case() {
    let expectation = PromptExpectation::CaseInsensitiveContains {
        value: "Crucible-Smoke".to_string(),
    };
    assert!(prompt_expectation_passes("this has crucible-smoke in it", &expectation).unwrap());
    assert!(prompt_expectation_passes("THIS HAS CRUCIBLE-SMOKE IN IT", &expectation).unwrap());
    assert!(!prompt_expectation_passes("no match here", &expectation).unwrap());
}

#[test]
fn prompt_expectation_regex_matches_and_refuses_to_compile_garbage() {
    let expectation = PromptExpectation::Regex {
        pattern: r"^\d{3}-\d{4}$".to_string(),
    };
    assert!(prompt_expectation_passes("555-1234", &expectation).unwrap());
    assert!(!prompt_expectation_passes("not a phone number", &expectation).unwrap());

    let malformed = PromptExpectation::Regex {
        pattern: "(unclosed".to_string(),
    };
    let err = prompt_expectation_passes("anything", &malformed)
        .expect_err("an unclosed group must refuse to compile, not panic");
    assert!(
        err.to_string().contains("(unclosed"),
        "error names the offending pattern: {err}"
    );
}

#[test]
fn prompt_expectation_strict_json_requires_parseable_exact_json() {
    let expectation = PromptExpectation::StrictJson {
        value: serde_json::json!({"answer":"CRU-42","ok":true}),
    };
    assert!(prompt_expectation_passes(r#"{"answer":"CRU-42","ok":true}"#, &expectation).unwrap());
    assert!(!prompt_expectation_passes(r#"{"ok":true,"answer":"wrong"}"#, &expectation).unwrap());
    assert!(!prompt_expectation_passes(
        r#"Here is JSON: {"answer":"CRU-42","ok":true}"#,
        &expectation,
    )
    .expect("strict_json treats prose-wrapped JSON as a miss"));
}

#[test]
fn prompt_expectation_python_unit_test_executes_committed_test_source() {
    let expectation = PromptExpectation::PythonUnitTest {
        test_source:
            "from solution import normalize\nassert normalize(['b', 'a', 'b']) == ['a', 'b']\n"
                .to_string(),
        timeout_ms: Some(1000),
    };
    assert!(prompt_expectation_passes(
        "def normalize(values):\n    return sorted(set(values))\n",
        &expectation
    )
    .expect("passing python unit test runs"));
    assert!(!prompt_expectation_passes(
        "def normalize(values):\n    return values\n",
        &expectation
    )
    .expect("failing python unit test runs"));
}

#[test]
fn check_prompt_regexes_names_the_task_with_the_bad_pattern() {
    let tasks = vec![
        PromptBenchmarkTask {
            task_id: "fine".to_string(),
            class: None,
            summary: None,
            context_file: None,
            prompt: "p".to_string(),
            expectation: PromptExpectation::Regex {
                pattern: "ok".to_string(),
            },
            tracked: Vec::new(),
        },
        PromptBenchmarkTask {
            task_id: "broken".to_string(),
            class: None,
            summary: None,
            context_file: None,
            prompt: "p".to_string(),
            expectation: PromptExpectation::Regex {
                pattern: "[".to_string(),
            },
            tracked: Vec::new(),
        },
    ];
    let err = check_prompt_regexes(&tasks).expect_err("the second task's pattern is invalid");
    assert!(err.to_string().contains("broken"), "{err}");
}

#[test]
fn run_prompt_benchmark_refuses_a_malformed_regex_before_any_model_call() {
    let temp =
        std::env::temp_dir().join(format!("crucible-prompt-bad-regex-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let spec_path = temp.join("prompt-bad-regex.json");
    std::fs::write(&spec_path, "{}").expect("write placeholder spec path");
    let spec = EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: "prompt-bad-regex".to_string(),
        title: None,
        context: None,
        task: "prompt-bad-regex".to_string(),
        inputs: String::new(),
        outputs: String::new(),
        fixtures: Vec::new(),
        graders: crucible_core::GraderManifest {
            graders: vec![crucible_core::Grader {
                id: "regex_rubric".to_string(),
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
        kind: RunnerKind::PromptBenchmark,
        corpus: CorpusSpec::PromptBenchmark {
            config: PromptModelConfig {
                provider: ModelProvider::OpenRouter,
                model: "test/model".to_string(),
                system_prompt: "Answer exactly.".to_string(),
                credential_env: "OPENROUTER_API_KEY".to_string(),
                max_output_units: None,
                temperature: None,
                harness: None,
                tool_allowlist: Vec::new(),
                request_timeout_seconds: None,
                prompt_variants: Vec::new(),
            },
            tasks: vec![PromptBenchmarkTask {
                task_id: "broken".to_string(),
                class: None,
                summary: None,
                context_file: None,
                prompt: "irrelevant".to_string(),
                expectation: PromptExpectation::Regex {
                    pattern: "(unclosed".to_string(),
                },
                tracked: Vec::new(),
            }],
        },
    };

    // No OPENROUTER_API_KEY is set in this test process, and the client
    // is never reached: run_prompt_benchmark checks every Regex pattern
    // before it even builds an OpenRouterClient, so if this refused for
    // the credential instead of the pattern, the assertion below would
    // catch it.
    let err = run_prompt_benchmark(&spec, &runner, &spec_path, &temp, &RunOptions::default())
        .expect_err("a malformed regex must refuse before any model call");
    let full_chain = format!("{err:#}");
    assert!(
        full_chain.contains("(unclosed") && full_chain.contains("broken"),
        "error chain names the pattern and the task, not a credential complaint: {full_chain}"
    );
}
