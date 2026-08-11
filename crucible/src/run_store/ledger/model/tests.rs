use super::*;
use crate::run_store::ledger::tests::{registration, scratch};

#[test]
fn system_prompt_changes_definition_digest() {
    let root = scratch("system-prompt-identity");
    let mut first = registration(&root).definition;
    first.definition = serde_json::json!({"system_prompt": "prompt-one"});
    let mut second = first.clone();
    second.definition = serde_json::json!({"system_prompt": "prompt-two"});
    assert_ne!(
        definition_material(&first).unwrap().0,
        definition_material(&second).unwrap().0
    );
}
#[test]
fn terminal_validation_rejects_missing_failures_and_invalid_scores() {
    let missing_failure = TerminalOutcome {
        status: "failed".to_string(),
        outcome: "unknown".to_string(),
        ..TerminalOutcome::default()
    };
    assert!(validate_terminal(&missing_failure)
        .unwrap_err()
        .to_string()
        .contains("failure class and code"));
    let mut denominator = missing_failure.clone();
    denominator.failure_class = Some("provider".to_string());
    denominator.failure_code = Some("timeout".to_string());
    denominator.score.successes = Some(1);
    denominator.score.sample_size = Some(1);
    assert!(validate_terminal(&denominator)
        .unwrap_err()
        .to_string()
        .contains("must not carry score fields"));
    let mut failure_metadata = TerminalOutcome {
        status: "completed".to_string(),
        outcome: "pass".to_string(),
        quality_eligible: true,
        score: ScoreFields {
            successes: Some(1),
            sample_size: Some(1),
            point: Some(1.0),
            ..ScoreFields::default()
        },
        ..TerminalOutcome::default()
    };
    failure_metadata.failure_class = Some("provider".to_string());
    assert!(validate_terminal(&failure_metadata)
        .unwrap_err()
        .to_string()
        .contains("failure metadata"));
    let mut bad_score = TerminalOutcome {
        status: "completed".to_string(),
        outcome: "fail".to_string(),
        score: ScoreFields {
            successes: Some(2),
            sample_size: Some(1),
            point: Some(1.0),
            ..ScoreFields::default()
        },
        ..TerminalOutcome::default()
    };
    assert!(validate_terminal(&bad_score)
        .unwrap_err()
        .to_string()
        .contains("must not exceed"));
    bad_score.score.successes = Some(1);
    bad_score.score.lower = Some(0.9);
    bad_score.score.upper = Some(0.8);
    bad_score.score.confidence = Some(0.95);
    bad_score.score.interval_method = Some("wilson".to_string());
    assert!(validate_terminal(&bad_score)
        .unwrap_err()
        .to_string()
        .contains("lower bound"));
    bad_score.score.lower = Some(0.0);
    bad_score.score.upper = Some(1.0);
    bad_score.usage.cost_usd = Some(-0.1);
    assert!(validate_terminal(&bad_score)
        .unwrap_err()
        .to_string()
        .contains("cost_usd"));
}
