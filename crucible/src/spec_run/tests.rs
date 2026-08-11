use super::*;
mod agentic_evidence;
mod agentic_execution;
mod endpoint;
mod execution;
mod harbor;
mod key_recall;
mod prompt_benchmark;
mod reporting;
mod validation;

fn minimal_spec(title: Option<&str>, task: &str) -> EvalSpec {
    EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: String::new(),
        title: title.map(str::to_string),
        context: None,
        task: task.to_string(),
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
    }
}

/// A fake judge that replies with each queued output in call order — one
/// per task, so different tasks (e.g. a real candidate vs. a canary) get
/// distinct verdicts. Also records every `user_prompt` it was called
/// with, in order, so tests can assert on exactly what was sent (e.g.
/// that a reference exemplar was injected, or that a format-sensitivity
/// probe reordered the prompt) without a separate mock.
struct QueuedModelClient {
    outputs: std::cell::RefCell<std::collections::VecDeque<&'static str>>,
    prompts: std::cell::RefCell<Vec<String>>,
}

impl QueuedModelClient {
    fn new(outputs: Vec<&'static str>) -> Self {
        Self {
            outputs: std::cell::RefCell::new(outputs.into_iter().collect()),
            prompts: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn recorded_prompts(&self) -> Vec<String> {
        self.prompts.borrow().clone()
    }
}

impl ModelClient for QueuedModelClient {
    fn complete(&self, request: ModelRequest<'_>) -> anyhow::Result<ModelResponse> {
        self.prompts
            .borrow_mut()
            .push(request.user_prompt.to_string());
        let output = self
            .outputs
            .borrow_mut()
            .pop_front()
            .expect("QueuedModelClient ran out of queued outputs");
        Ok(ModelResponse {
            output: output.to_string(),
            response_id: Some(format!("fake:{}", request.model)),
            response_model: Some(request.model.to_string()),
            input_units: Some(7),
            output_units: Some(3),
            total_units: Some(10),
            cost_usd: Some(0.0),
        })
    }
}

fn agentic_judge_spec() -> EvalSpec {
    EvalSpec {
        schema_version: crucible_core::EVAL_SPEC_SCHEMA.to_string(),
        id: "agentic-judge-smoke".to_string(),
        title: None,
        context: None,
        task: "agentic-judge-smoke".to_string(),
        inputs: String::new(),
        outputs: String::new(),
        fixtures: Vec::new(),
        graders: crucible_core::GraderManifest {
            graders: vec![crucible_core::Grader {
                id: "model-judge".to_string(),
                kind: GraderKind::Agentic,
            }],
        },
        baselines: Vec::new(),
        aggregation: AggregationMethod::Proportion,
        uncertainty: crucible_core::UncertaintyRule::default(),
        decision: String::new(),
        min_effect_of_interest: None,
        runner: None,
    }
}

fn agentic_judge_config() -> AgenticJudgeConfig {
    AgenticJudgeConfig {
        provider: ModelProvider::OpenRouter,
        model: "test/judge".to_string(),
        judge_prompt: "Grade the candidate against the rubric.".to_string(),
        credential_env: "OPENROUTER_API_KEY".to_string(),
        temperature: Some(0),
        generator_model: None,
        harness: None,
        tool_allowlist: Vec::new(),
        format_sensitivity_check: false,
        previous_evidence_path: None,
    }
}
