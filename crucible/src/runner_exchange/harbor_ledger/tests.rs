use super::*;

fn direct_fixture() -> (
    RunnerExchangeRequest,
    RunnerExchangeResult,
    CanonicalTaskReceipt,
) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("runner-exchange-census");
    let options = HarborIngestOptions {
        root: root.clone(),
        ..HarborIngestOptions::default()
    };
    let (request, result, prepared) = prepare_harbor_ingest(
        &root.join("request.json"),
        &root.join("result.json"),
        &root.join("trial.json"),
        Some(&root.join("grader.json")),
        &options,
        &root.join("direct-status-tests.sqlite"),
    )
    .expect("valid Harbor census fixture");
    (request, result, prepared.receipt)
}

#[test]
fn direct_harbor_runtime_reliability_is_failed() {
    for (class, code, retryable) in [
        ("harness", "harbor_execution_failed", true),
        ("timeout", "timeout", true),
        ("harness", "spawn_error", false),
    ] {
        let (request, mut result, mut receipt) = direct_fixture();
        receipt.trial_status = "reliability_failure".to_string();
        receipt.failure_class = Some(class.to_string());
        receipt.failure_stage = Some("run".to_string());
        receipt.failure_code = Some(code.to_string());
        result.error = Some(crucible_core::ExchangeError {
            code: code.to_string(),
            message: format!("{code} failure"),
            retryable,
            detail: serde_json::Value::Null,
        });

        let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new())
            .expect("valid direct Harbor outcome");
        assert_eq!(outcome.status(), "failed", "{code}");
        assert_eq!(outcome.failure_class(), Some(class), "{code}");
        assert_eq!(outcome.failure_code(), Some(code), "{code}");
        assert_eq!(outcome.retryable(), Some(retryable), "{code}");
    }
}

#[test]
fn direct_harbor_non_runtime_reliability_is_invalid() {
    let (request, mut result, mut receipt) = direct_fixture();
    receipt.trial_status = "reliability_failure".to_string();
    receipt.failure_class = Some("scope".to_string());
    receipt.failure_stage = Some("collect".to_string());
    receipt.failure_code = Some("confinement_violation".to_string());
    result.error = Some(crucible_core::ExchangeError {
        code: "confinement_violation".to_string(),
        message: "Harbor confinement violation".to_string(),
        retryable: false,
        detail: serde_json::Value::Null,
    });

    let outcome = direct_harbor_outcome(&request, &result, &receipt, Vec::new())
        .expect("valid direct Harbor outcome");
    assert_eq!(outcome.status(), "invalid");
    assert_eq!(outcome.failure_class(), Some("scope"));
    assert_eq!(outcome.failure_code(), Some("confinement_violation"));
    assert_eq!(outcome.retryable(), Some(false));
}
