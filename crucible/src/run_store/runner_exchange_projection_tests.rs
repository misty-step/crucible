use super::*;
use crucible_core::{ExchangeError, RunnerExchangeResult};

fn fixture(tag: &str) -> (PathBuf, RunnerExchangeRequest, RunnerExchangeResult) {
    let root = std::env::temp_dir().join(format!(
        "crucible-runner-exchange-storage-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let request = serde_json::from_str(include_str!(
        "../../../crucible-core/tests/fixtures/runner-exchange/generic-request.json"
    ))
    .unwrap();
    let mut result: RunnerExchangeResult = serde_json::from_str(include_str!(
        "../../../crucible-core/tests/fixtures/runner-exchange/generic-result.json"
    ))
    .unwrap();
    result.status = ExchangeStatus::ExecutionError;
    result.output = None;
    result.evidence.clear();
    result.usage = None;
    result.error = Some(ExchangeError {
        code: "process_exit".to_string(),
        message: "provider process exited".to_string(),
        retryable: false,
        detail: serde_json::json!({"exit_code": 1}),
    });
    (root, request, result)
}

fn persist_runner_exchange_projection_for_test(
    db: &Path,
    registration: &AttemptRegistration,
) -> anyhow::Result<i64> {
    let mut conn = rusqlite::Connection::open(db)?;
    let tx = conn.transaction()?;
    let record_id = persist_runner_exchange_projection_tx(&tx, registration)?;
    tx.commit()?;
    Ok(record_id)
}

#[test]
fn runner_exchange_projection_requires_canonical_finalize_and_retries_idempotently() {
    let (root, request, result) = fixture("projection");
    let db = root.join("runner-exchange.sqlite");
    let registration = crate::runner_exchange::ledger_registration(&request).unwrap();
    let outcome = crate::runner_exchange::ledger_outcome(&result).unwrap();
    ledger::register_attempt(&db, &registration).unwrap();

    assert!(
        persist_runner_exchange_projection_for_test(&db, &registration).is_err(),
        "the compatibility projection cannot precede canonical finalization"
    );
    finalize_and_project_runner_exchange(&db, &registration, &outcome, &root).unwrap();
    let first = persist_runner_exchange_projection_for_test(&db, &registration).unwrap();
    let second = persist_runner_exchange_projection_for_test(&db, &registration).unwrap();
    assert_eq!(first, second);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let (count, request_json, result_json): (i64, String, String) = conn
        .query_row(
            "SELECT count(*), min(request_json), min(result_json)
             FROM runner_exchange_records WHERE invocation_id = ?1 AND exchange_id = ?2",
            rusqlite::params![request.provenance.invocation_id, request.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&request_json).unwrap(),
        serde_json::to_value(&request).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&result_json).unwrap(),
        serde_json::to_value(&result).unwrap()
    );
    conn.execute(
        "UPDATE runner_exchange_records SET result_json = '{\"conflict\":true}'
         WHERE invocation_id = ?1 AND exchange_id = ?2",
        rusqlite::params![request.provenance.invocation_id, request.exchange_id],
    )
    .unwrap();
    drop(conn);

    let error = finalize_and_project_runner_exchange(&db, &registration, &outcome, &root)
        .expect_err("a changed projection must not overwrite canonical data");
    assert!(
        format!("{error:#}").contains("conflicting Runner Exchange projection"),
        "{error:#}"
    );
    let canonical = ledger::show_attempt(&db, &registration.identity.attempt_id).unwrap();
    assert_eq!(canonical.attempt.status, "failed");
    assert_eq!(canonical.attempt.outcome, "unknown");
    assert_eq!(
        canonical.attempt.failure_code.as_deref(),
        Some("process_exit")
    );
}

#[test]
fn runner_exchange_projection_failure_rolls_back_before_failure_retry() {
    let (root, request, result) = fixture("projection-rollback");
    let db = root.join("runner-exchange.sqlite");
    let registration = crate::runner_exchange::ledger_registration(&request).unwrap();
    let outcome = crate::runner_exchange::ledger_outcome(&result).unwrap();
    ledger::register_attempt(&db, &registration).unwrap();

    let error = ledger::finalize_attempt_with(&db, &registration, &outcome, &root, |tx| {
        persist_runner_exchange_projection_tx(tx, &registration)?;
        Err(anyhow::anyhow!("injected projection callback failure"))
    })
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("injected projection callback failure"),
        "{error:#}"
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM eval_attempts WHERE attempt_id = ?1",
            [&registration.identity.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    let projection_count: i64 = conn
        .query_row("SELECT count(*) FROM runner_exchange_records", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, "registered");
    assert_eq!(projection_count, 0);
    drop(conn);

    let mut failure = result;
    failure.status = ExchangeStatus::Refused;
    failure.error = Some(ExchangeError {
        code: "ledger_persistence_failed".to_string(),
        message: "injected projection callback failure".to_string(),
        retryable: false,
        detail: serde_json::json!({}),
    });
    let failure_outcome = crate::runner_exchange::ledger_outcome(&failure).unwrap();
    finalize_and_project_runner_exchange(&db, &registration, &failure_outcome, &root).unwrap();

    let canonical = ledger::show_attempt(&db, &registration.identity.attempt_id).unwrap();
    assert_eq!(canonical.attempt.status, "invalid");
    assert_eq!(
        canonical.attempt.failure_code.as_deref(),
        Some("ledger_persistence_failed")
    );
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (count, result_json): (i64, String) = conn
        .query_row(
            "SELECT count(*), min(result_json)
             FROM runner_exchange_records WHERE invocation_id = ?1 AND exchange_id = ?2",
            rusqlite::params![request.provenance.invocation_id, request.exchange_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(count, 1);
    let stored: Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(stored["status"], "refused");
    assert_eq!(stored["error"]["code"], "ledger_persistence_failed");
}
