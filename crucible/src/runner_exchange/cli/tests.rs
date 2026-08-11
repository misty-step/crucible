use super::*;
use crate::runner_exchange::tests::{request, temp_root};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};

#[test]
fn runner_exchange_definition_excludes_model_and_harness_treatment() {
    let root = temp_root("ledger-definition-treatment");
    let first = request(&root, "runner.sh");
    let mut second = first.clone();
    second.candidate.harness = "different-harness".to_string();
    second.candidate.harness_version = "2".to_string();
    second.candidate.model.as_mut().unwrap().name = "different-model".to_string();

    let first = super::ledger_registration(&first).unwrap();
    let second = super::ledger_registration(&second).unwrap();
    assert_eq!(first.definition, second.definition);
    assert_ne!(first.treatment, second.treatment);
}

#[test]
fn runner_exchange_identity_encoding_does_not_alias_delimited_pairs() {
    let root = temp_root("ledger-identity-pairs");
    let mut first = request(&root, "runner.sh");
    first.provenance.invocation_id = "a:b".to_string();
    first.exchange_id = "c".to_string();
    let mut second = first.clone();
    second.provenance.invocation_id = "a".to_string();
    second.exchange_id = "b:c".to_string();

    let first = super::ledger_registration(&first).unwrap();
    let second = super::ledger_registration(&second).unwrap();
    assert_ne!(first.identity.attempt_id, second.identity.attempt_id);
    assert_ne!(
        first.identity.idempotency_key,
        second.identity.idempotency_key
    );
}

#[test]
fn runner_exchange_runtime_and_invalid_failures_have_distinct_statuses() {
    let root = temp_root("ledger-failure-statuses");
    let request = request(&root, "runner.sh");
    let timeout = super::failure_result(
        &request,
        ExchangeStatus::Timeout,
        "timeout",
        "provider timed out".to_string(),
        serde_json::json!({}),
        super::FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: None,
        },
    );
    let timeout_outcome = super::ledger_outcome(&timeout).unwrap();
    assert_eq!(timeout_outcome.status(), "failed");
    assert_eq!(timeout_outcome.outcome(), "unknown");
    assert_eq!(timeout_outcome.failure_class(), Some("timeout"));
    assert_eq!(timeout_outcome.failure_code(), Some("timeout"));
    assert_eq!(timeout_outcome.retryable(), Some(true));

    let refused = super::refusal_result(
        &request,
        "invalid_request",
        "request is malformed",
        serde_json::json!({}),
        None,
    );
    let refused_outcome = super::ledger_outcome(&refused).unwrap();
    assert_eq!(refused_outcome.status(), "invalid");
    assert_eq!(refused_outcome.outcome(), "unknown");
    assert_eq!(refused_outcome.failure_class(), Some("refused"));
    assert_eq!(refused_outcome.failure_code(), Some("invalid_request"));
    assert_eq!(refused_outcome.retryable(), Some(false));
}
#[test]
fn runner_exchange_projection_redacts_nested_sensitive_values() {
    let root = temp_root("ledger-projection-redaction");
    let db = root.join("runner-exchange.sqlite");
    let marker = "fixture-redaction-marker";
    let mut request = request(&root, "runner.sh");
    request.adapter_payload = json!({
        "nested": {
            "API_KEY": marker,
            "secret": marker,
            "safe": "request-value",
            "items": [{"authorization": marker}, {"safe": 7}]
        }
    });
    request.extra.insert(
        "extra_fields".to_string(),
        json!({"TOKEN": marker, "safe": "extra-value"}),
    );
    let mut result = super::failure_result(
        &request,
        ExchangeStatus::ExecutionError,
        "process_exit",
        "provider process exited".to_string(),
        json!({
            "nested": {"pAsSwOrD": marker, "safe": "failure-value"}
        }),
        super::FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: Some(1),
        },
    );
    result.adapter_payload = json!({
        "nested": {"cookie": marker, "safe": "result-value"}
    });
    result.extra.insert(
        "extra_fields".to_string(),
        json!({"credential": marker, "safe": "result-extra-value"}),
    );

    let registration = super::ledger_registration(&request).unwrap();
    let registered = crate::run_store::ledger::register_attempt(&db, &registration).unwrap();
    let mut equivalent_request = request.clone();
    equivalent_request.adapter_payload["nested"]["API_KEY"] = json!("different-secret");
    equivalent_request.extra.get_mut("extra_fields").unwrap()["TOKEN"] = json!("different-secret");
    let equivalent_registration = super::ledger_registration(&equivalent_request).unwrap();
    let equivalent_registered =
        crate::run_store::ledger::register_attempt(&db, &equivalent_registration).unwrap();
    assert_eq!(
        registered.treatment_digest,
        equivalent_registered.treatment_digest
    );
    super::finalize_and_project(&db, &root, &request, &result).unwrap();

    let conn = rusqlite::Connection::open(&db).unwrap();
    let (
        request_json,
        result_json,
        record_json,
        treatment_json,
        registered_event_json,
        terminal_event_json,
    ): (String, String, String, String, String, String) = conn
        .query_row(
            "SELECT r.request_json, r.result_json, a.record_json, t.requested_json,
                    (SELECT detail_json FROM eval_attempt_events
                     WHERE attempt_id = a.attempt_id AND sequence = 0),
                    (SELECT detail_json FROM eval_attempt_events
                     WHERE attempt_id = a.attempt_id AND status != 'registered'
                     ORDER BY sequence DESC LIMIT 1)
             FROM runner_exchange_records r
             JOIN eval_attempts a ON a.attempt_id = ?1
             JOIN eval_treatments t ON t.treatment_digest = a.treatment_digest
             WHERE r.invocation_id = ?2 AND r.exchange_id = ?3",
            rusqlite::params![
                registration.identity.attempt_id,
                request.provenance.invocation_id,
                request.exchange_id,
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    for raw in [
        &request_json,
        &result_json,
        &record_json,
        &treatment_json,
        &registered_event_json,
        &terminal_event_json,
    ] {
        assert!(!raw.contains(marker), "durable JSON leaked the raw marker");
    }
    let stored_request: Value = serde_json::from_str(&request_json).unwrap();
    assert_eq!(
        stored_request["adapter_payload"]["nested"]["API_KEY"],
        "[REDACTED]"
    );
    assert_eq!(
        stored_request["adapter_payload"]["nested"]["secret"],
        "[REDACTED]"
    );
    assert_eq!(
        stored_request["adapter_payload"]["nested"]["safe"],
        "request-value"
    );
    assert_eq!(stored_request["extra_fields"]["TOKEN"], "[REDACTED]");
    assert_eq!(stored_request["extra_fields"]["safe"], "extra-value");
    let stored_result: Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(
        stored_result["error"]["detail"]["nested"]["pAsSwOrD"],
        "[REDACTED]"
    );
    assert_eq!(
        stored_result["adapter_payload"]["nested"]["cookie"],
        "[REDACTED]"
    );
    assert_eq!(stored_result["extra_fields"]["credential"], "[REDACTED]");
    assert_eq!(stored_result["extra_fields"]["safe"], "result-extra-value");
    let canonical_record: Value = serde_json::from_str(&record_json).unwrap();
    let registered_event: Value = serde_json::from_str(&registered_event_json).unwrap();
    let terminal_event: Value = serde_json::from_str(&terminal_event_json).unwrap();
    assert_eq!(canonical_record["request_envelope"], stored_request);
    assert_eq!(
        canonical_record["terminal"]["result_envelope"],
        stored_result
    );
    assert_eq!(registered_event["request_envelope"], stored_request);
    assert_eq!(terminal_event["result_envelope"], stored_result);
    let stored_treatment: Value = serde_json::from_str(&treatment_json).unwrap();
    assert_eq!(
        stored_treatment["extra"]["extra_fields"]["TOKEN"],
        "[REDACTED]"
    );
}
#[test]
fn runner_exchange_failure_finalizes_as_invalid_unknown() {
    let root = temp_root("ledger-failure-finalization");
    let db = root.join("runner-exchange.sqlite");
    let request = request(&root, "runner.sh");
    let registration = super::ledger_registration(&request).unwrap();
    crate::run_store::ledger::register_attempt(&db, &registration).unwrap();
    let result = super::refusal_result(
        &request,
        "timeout",
        "provider timed out".to_string(),
        serde_json::json!({}),
        None,
    );
    let outcome = super::ledger_outcome(&result).unwrap();
    crate::run_store::ledger::finalize_attempt(&db, &registration, &outcome, &root).unwrap();

    let conn = rusqlite::Connection::open(&db).unwrap();
    let row: (String, String, String, String, i64) = conn
        .query_row(
            "SELECT status, outcome, failure_class, failure_code, quality_eligible
             FROM eval_attempts WHERE attempt_id = ?1",
            [&registration.identity.attempt_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "invalid".into(),
            "unknown".into(),
            "refused".into(),
            "timeout".into(),
            0
        )
    );
}

#[test]
fn runner_exchange_terminal_retry_reuses_exact_content_and_rejects_conflict() {
    let root = temp_root("ledger-terminal-retry");
    let db = root.join("runner-exchange.sqlite");
    let request = request(&root, "runner.sh");
    let registration = super::ledger_registration(&request).unwrap();
    crate::run_store::ledger::register_attempt(&db, &registration).unwrap();
    let result = super::refusal_result(
        &request,
        "spawn_error",
        "provider could not start".to_string(),
        serde_json::json!({}),
        None,
    );
    let outcome = super::ledger_outcome(&result).unwrap();
    let first =
        crate::run_store::ledger::finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let second =
        crate::run_store::ledger::finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert!(!first.reused);
    assert!(second.reused);
    assert_eq!(first.record_digest, second.record_digest);

    let mut conflict_value = serde_json::to_value(&outcome).unwrap();
    conflict_value["failure_code"] = serde_json::json!("different_failure");
    let conflict: crate::run_store::ledger::TerminalOutcome =
        serde_json::from_value(conflict_value).unwrap();
    assert!(
        crate::run_store::ledger::finalize_attempt(&db, &registration, &conflict, &root,).is_err()
    );
}

#[test]
fn concurrent_runner_exchange_claims_provider_execution_once() {
    let root = temp_root("ledger-execution-claim");
    let db = root.join("runner-exchange.sqlite");
    let registration = super::ledger_registration(&request(&root, "runner.sh")).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let provider_calls = Arc::new(AtomicU32::new(0));
    let mut callers = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let provider_calls = Arc::clone(&provider_calls);
        let db = db.clone();
        let registration = registration.clone();
        callers.push(std::thread::spawn(move || {
            barrier.wait();
            let claimed = crate::run_store::ledger::register_and_claim_attempt(&db, &registration)
                .expect("register and claim attempt");
            if claimed.execution_claimed {
                provider_calls.fetch_add(1, Ordering::SeqCst);
            }
            claimed
        }));
    }
    let claims = callers
        .into_iter()
        .map(|caller| caller.join().expect("claim caller"))
        .collect::<Vec<_>>();
    assert_eq!(
        claims
            .iter()
            .filter(|claim| claim.execution_claimed)
            .count(),
        1
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT status FROM eval_attempt_events
             WHERE attempt_id = ?1 ORDER BY sequence",
        )
        .unwrap();
    let events = statement
        .query_map([&registration.identity.attempt_id], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(events, vec!["registered", "executing"]);
}

#[test]
fn terminal_runner_exchange_replay_cannot_reclaim_or_mutate_result() {
    let root = temp_root("ledger-terminal-claim");
    let db = root.join("runner-exchange.sqlite");
    let request = request(&root, "runner.sh");
    let registration = super::ledger_registration(&request).unwrap();
    let first = crate::run_store::ledger::register_and_claim_attempt(&db, &registration).unwrap();
    assert!(first.execution_claimed);
    let result = super::refusal_result(
        &request,
        "spawn_error",
        "provider could not start".to_string(),
        serde_json::json!({}),
        None,
    );
    let outcome = super::ledger_outcome(&result).unwrap();
    let finalized =
        crate::run_store::ledger::finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let before: String = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT record_digest FROM eval_attempts WHERE attempt_id = ?1",
            [&registration.identity.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    let replay = crate::run_store::ledger::register_and_claim_attempt(&db, &registration).unwrap();
    assert!(!replay.execution_claimed);
    assert_eq!(replay.status, finalized.status);
    let after: String = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT record_digest FROM eval_attempts WHERE attempt_id = ?1",
            [&registration.identity.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after, before);
}
