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
fn terminal_deserialization_rejects_invalid_state_combinations() {
    let error = |value| {
        serde_json::from_value::<TerminalOutcome>(value)
            .unwrap_err()
            .to_string()
    };
    assert!(error(serde_json::json!({
        "status": "",
        "outcome": "unknown",
        "quality_eligible": false
    }))
    .contains("terminal status"));
    assert!(error(serde_json::json!({
        "status": "completed",
        "outcome": "pass",
        "quality_eligible": false
    }))
    .contains("positive sample_size and point"));
    assert!(error(serde_json::json!({
        "status": "failed",
        "outcome": "unknown",
        "quality_eligible": false
    }))
    .contains("failure class and code"));
    assert!(error(serde_json::json!({
        "status": "failed",
        "outcome": "unknown",
        "quality_eligible": false,
        "failure_class": "provider",
        "failure_code": "timeout",
        "score": {"successes": 1, "sample_size": 1}
    }))
    .contains("must not carry score fields"));
    assert!(error(serde_json::json!({
        "status": "completed",
        "outcome": "pass",
        "quality_eligible": true,
        "failure_class": "provider",
        "score": {"successes": 1, "sample_size": 1, "point": 1.0}
    }))
    .contains("failure metadata"));
    assert!(error(serde_json::json!({
        "status": "completed",
        "outcome": "fail",
        "quality_eligible": false,
        "score": {"successes": 2, "sample_size": 1, "point": 1.0}
    }))
    .contains("must not exceed"));
    assert!(error(serde_json::json!({
        "status": "completed",
        "outcome": "fail",
        "quality_eligible": false,
        "score": {
            "successes": 1,
            "sample_size": 1,
            "point": 1.0,
            "lower": 0.9,
            "upper": 0.8,
            "confidence": 0.95,
            "interval_method": "wilson"
        }
    }))
    .contains("lower bound"));
    assert!(error(serde_json::json!({
        "status": "completed",
        "outcome": "fail",
        "quality_eligible": false,
        "score": {"successes": 0, "sample_size": 1, "point": 0.0},
        "usage": {"cost_usd": -0.1}
    }))
    .contains("cost_usd"));
}

#[test]
fn terminal_constructors_preserve_wire_fields() {
    let completed = TerminalOutcome::completed_pass(
        ScoreFields {
            successes: Some(1),
            sample_size: Some(1),
            point: Some(1.0),
            ..ScoreFields::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(completed).unwrap(),
        serde_json::json!({
            "status": "completed",
            "outcome": "pass",
            "quality_eligible": true,
            "score": {"successes": 1, "sample_size": 1, "point": 1.0},
            "usage": {},
            "artifacts": [],
            "missing_artifacts": []
        })
    );

    let invalid =
        TerminalOutcome::invalid("provider".to_string(), "timeout".to_string(), Some(true))
            .unwrap();
    assert_eq!(
        serde_json::to_value(invalid).unwrap(),
        serde_json::json!({
            "status": "invalid",
            "outcome": "unknown",
            "quality_eligible": false,
            "failure_class": "provider",
            "failure_code": "timeout",
            "retryable": true,
            "score": {},
            "usage": {},
            "artifacts": [],
            "missing_artifacts": []
        })
    );
    assert!(TerminalOutcome::failed(" ".to_string(), "timeout".to_string(), Some(true)).is_err());
}
