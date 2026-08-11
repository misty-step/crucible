use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use super::artifacts::{
    cas_path, copy_cas_object, ensure_cas_staging_ancestry_with_sync, hash_file, ingest_artifacts,
    publish_staged_objects_with_sync, verify_artifact_references,
};
use super::maintenance::backup_stage_path;
#[cfg(target_os = "linux")]
use super::maintenance::{
    create_restore_target_parent_with_sync, install_restore_targets_selected_with_hooks,
    load_backup, restore_with_install_hook, BackupManifest,
};
use super::model::{definition_material, validate_terminal};
use super::*;

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("crucible-ledger-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn registration(_root: &Path) -> AttemptRegistration {
    AttemptRegistration {
        identity: AttemptIdentity {
            attempt_id: "attempt-1".to_string(),
            idempotency_key: "key-1".to_string(),
            source: "test".to_string(),
            benchmark_id: "bench".to_string(),
            task_id: Some("task".to_string()),
        },
        definition: NormalizedDefinition {
            eval_id: "eval".to_string(),
            schema_version: Some("v1".to_string()),
            definition: serde_json::json!({"b": 2, "a": 1}),
            source_repo: Some("misty-step/crucible".to_string()),
            source_revision: Some("0123456789abcdef".to_string()),
        },
        treatment: RequestedTreatment {
            model_provider: Some("provider".to_string()),
            model_name: Some("model".to_string()),
            reasoning_effort: None,
            harness_name: Some("harness".to_string()),
            harness_version: None,
            composition: Some("full".to_string()),
            requested: serde_json::json!({"model_name":"model"}),
        },
        request_envelope: None,
    }
}

fn completed(root: &Path) -> TerminalOutcome {
    let artifact = root.join("evidence.txt");
    fs::write(&artifact, b"durable evidence").unwrap();
    TerminalOutcome {
        status: "completed".to_string(),
        outcome: "pass".to_string(),
        quality_eligible: true,
        observed_composition: Some("full".to_string()),
        judge_calibration_status: Some("unlocked".to_string()),
        score: ScoreFields {
            metric: Some("pass_rate".to_string()),
            successes: Some(1),
            sample_size: Some(1),
            point: Some(1.0),
            lower: Some(0.2),
            upper: Some(1.0),
            confidence: Some(0.95),
            interval_method: Some("wilson".to_string()),
        },
        usage: UsageFields {
            input_tokens: Some(10),
            cache_tokens: Some(2),
            output_tokens: Some(3),
            cost_usd: Some(0.25),
            latency_ms: Some(100),
        },
        decision: Some("ship".to_string()),
        artifacts: vec![ArtifactPath {
            kind: "evidence".to_string(),
            path: PathBuf::from("evidence.txt"),
            expected_sha256: None,
            media_type: Some("text/plain".to_string()),
            required: true,
        }],
        ..TerminalOutcome::default()
    }
}
fn manifest_replay_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let root = scratch(tag);
    let db = root.join("ledger.sqlite");
    let source_root = root.join("source");
    fs::create_dir_all(&source_root).unwrap();
    let evidence = source_root.join("evidence.txt");
    fs::write(&evidence, b"replay evidence").unwrap();
    let (hash, _) = hash_file(&evidence).unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [{"eval_id":"eval","definition":{"x":1}}],
        "treatments": [{"name":"default","requested":{"model_name":"model"}}],
        "attempts": [{
            "attempt_id":"replay-attempt",
            "idempotency_key":"replay-key",
            "definition":"eval",
            "treatment":"default",
            "source":"test",
            "benchmark_id":"bench",
            "status":"completed",
            "outcome":"pass",
            "quality_eligible":true,
            "score":{"successes":1,"sample_size":1,"point":1.0},
            "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":format!("sha256:{hash}"),"media_type":"text/plain"}]
        }]
    });
    let manifest_path = root.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    import_manifest(&db, &manifest_path, &source_root).unwrap();
    let cas_object = cas_path(&artifacts_root(&db), &hash).unwrap();
    (root, db, source_root, manifest_path, cas_object)
}

#[test]
fn registration_commits_and_terminal_retry_is_idempotent() {
    let root = scratch("retry");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let first = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let second = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert!(!first.reused);
    assert!(second.reused);
    assert_eq!(first.record_digest, second.record_digest);
}

#[test]
fn invalid_attempts_cannot_enter_quality_denominators() {
    let root = scratch("invalid-quality");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let invalid = TerminalOutcome {
        status: "invalid".to_string(),
        outcome: "unknown".to_string(),
        quality_eligible: true,
        failure_class: Some("infrastructure".to_string()),
        failure_code: Some("provider_timeout".to_string()),
        retryable: Some(true),
        score: ScoreFields {
            sample_size: Some(1),
            point: Some(1.0),
            ..ScoreFields::default()
        },
        ..TerminalOutcome::default()
    };
    let error = finalize_attempt(&db, &registration, &invalid, &root).unwrap_err();
    assert!(error
        .to_string()
        .contains("failure metadata is incompatible with quality-eligible attempts"));
}

#[test]
fn wrong_artifact_digest_rolls_back_import_without_rows() {
    let root = scratch("digest");
    let db = root.join("ledger.sqlite");
    fs::write(root.join("evidence.txt"), b"evidence").unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [{"eval_id":"eval","definition":{"x":1}}],
        "treatments": [{"name":"default","requested":{"model_name":"model"}}],
        "attempts": [{
            "attempt_id":"a","idempotency_key":"k","definition":"eval","treatment":"default",
            "source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,
            "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":"sha256:0000000000000000000000000000000000000000000000000000000000000000"}]
        }]
    });
    let path = root.join("manifest.json");
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(import_manifest(&db, &path, &root).is_err());
    if db.exists() {
        let conn = Connection::open(db).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM eval_attempts", [], |row| row.get(0))
            .unwrap_or(0);
        assert_eq!(count, 0);
    }
}
#[test]
fn failed_import_cleans_early_copy_before_later_missing_artifact() {
    let root = scratch("failed-import-missing-later");
    let db = root.join("ledger.sqlite");
    fs::write(root.join("evidence.txt"), b"early evidence").unwrap();
    let (hash, _) = hash_file(&root.join("evidence.txt")).unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [{"eval_id":"eval","definition":{"x":1}}],
        "treatments": [{"name":"default","requested":{"model_name":"model"}}],
        "attempts": [
            {
                "attempt_id":"import-a","idempotency_key":"import-key-a","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"bench","status":"completed","outcome":"pass","quality_eligible":true,
                "score":{"successes":1,"sample_size":1,"point":1.0},
                "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":format!("sha256:{hash}")}]
            },
            {
                "attempt_id":"import-b","idempotency_key":"import-key-b","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"bench","status":"completed","outcome":"pass","quality_eligible":true,
                "score":{"successes":1,"sample_size":1,"point":1.0},
                "artifacts":[{"kind":"missing","path":"missing.txt"}]
            }
        ]
    });
    let manifest_path = root.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(import_manifest(&db, &manifest_path, &root).is_err());
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(
        report.ok,
        "failed import left integrity findings: {report:?}"
    );
    assert!(report.orphan_objects.is_empty());
    let conn = Connection::open(&db).unwrap();
    for table in ["eval_attempts", "eval_artifacts"] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "failed import left rows in {table}");
    }
}

#[test]
fn failed_import_cleans_created_cas_after_later_transaction_failure() {
    let root = scratch("failed-import-transaction");
    let db = root.join("ledger.sqlite");
    fs::write(root.join("evidence.txt"), b"transaction evidence").unwrap();
    let (hash, _) = hash_file(&root.join("evidence.txt")).unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [{"eval_id":"eval","definition":{"x":1}}],
        "treatments": [{"name":"default","requested":{"model_name":"model"}}],
        "attempts": [
            {
                "attempt_id":"import-a","idempotency_key":"import-key-a","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"bench","status":"completed","outcome":"pass","quality_eligible":true,
                "score":{"successes":1,"sample_size":1,"point":1.0},
                "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":format!("sha256:{hash}")}]
            },
            {
                "attempt_id":"import-a","idempotency_key":"import-key-a","definition":"eval","treatment":"default",
                "source":"test","benchmark_id":"bench","status":"failed","outcome":"fail","quality_eligible":false,
                "artifacts":[{"kind":"evidence","path":"evidence.txt","sha256":format!("sha256:{hash}")}]
            }
        ]
    });
    let manifest_path = root.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(import_manifest(&db, &manifest_path, &root).is_err());
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(
        report.ok,
        "failed import left integrity findings: {report:?}"
    );
    assert!(report.orphan_objects.is_empty());
    let conn = Connection::open(&db).unwrap();
    for table in ["eval_attempts", "eval_artifacts"] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "failed import left rows in {table}");
    }
}

#[test]
fn list_filters_every_operational_attempt_dimension() {
    let root = scratch("filters");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();

    let mut failed_registration = registration.clone();
    failed_registration.identity.attempt_id = "attempt-2".to_string();
    failed_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &failed_registration).unwrap();
    let failed = TerminalOutcome {
        status: "invalid".to_string(),
        outcome: "unknown".to_string(),
        quality_eligible: false,
        failure_class: Some("infrastructure".to_string()),
        failure_code: Some("provider_timeout".to_string()),
        ..TerminalOutcome::default()
    };
    finalize_attempt(&db, &failed_registration, &failed, &root).unwrap();

    let list = list_attempts(
        &db,
        &AttemptListFilter {
            eval_id: Some("eval".to_string()),
            benchmark_id: Some("bench".to_string()),
            task_id: Some("task".to_string()),
            model: Some("model".to_string()),
            harness: Some("harness".to_string()),
            composition: Some("full".to_string()),
            source: Some("test".to_string()),
            status: Some("completed".to_string()),
            outcome: Some("pass".to_string()),
            judge_calibration_status: Some("unlocked".to_string()),
            min_score: Some(0.9),
            max_score: Some(1.0),
            decision: Some("shi".to_string()),
            min_cost_usd: Some(0.2),
            max_cost_usd: Some(0.3),
            source_repo: Some("misty-step/crucible".to_string()),
            source_revision: Some("0123456789abcdef".to_string()),
            quality_eligible: Some(true),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(list.attempts.len(), 1);
    let attempt = &list.attempts[0];
    assert_eq!(attempt.composition.as_deref(), Some("full"));
    assert_eq!(
        attempt.judge_calibration_status.as_deref(),
        Some("unlocked")
    );
    assert_eq!(attempt.score, Some(1.0));
    assert_eq!(attempt.cost_usd, Some(0.25));
    assert_eq!(attempt.decision.as_deref(), Some("ship"));
    assert_eq!(attempt.source_repo.as_deref(), Some("misty-step/crucible"));

    let failures = list_attempts(
        &db,
        &AttemptListFilter {
            failure_class: Some("infrastructure".to_string()),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(failures.attempts.len(), 1);
    assert_eq!(
        failures.attempts[0].failure_code.as_deref(),
        Some("provider_timeout")
    );
}

#[test]
fn requested_and_observed_identity_filters_do_not_alias() {
    let root = scratch("identity-attribution");
    let db = root.join("ledger.sqlite");
    let mut registration = registration(&root);
    registration.treatment.model_name = Some("requested-model".to_string());
    registration.treatment.harness_name = Some("requested-harness".to_string());
    registration.treatment.composition = Some("requested-composition".to_string());
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.observed_model_name = Some("observed-model".to_string());
    outcome.observed_harness_name = Some("observed-harness".to_string());
    outcome.observed_composition = Some("observed-composition".to_string());
    finalize_attempt(&db, &registration, &outcome, &root).unwrap();

    let all = list_attempts(&db, &AttemptListFilter::default()).unwrap();
    assert_eq!(all.attempts.len(), 1);
    let row = &all.attempts[0];
    assert_eq!(row.model.as_deref(), Some("requested-model"));
    assert_eq!(row.harness.as_deref(), Some("requested-harness"));
    assert_eq!(row.composition.as_deref(), Some("requested-composition"));
    assert_eq!(row.observed_model.as_deref(), Some("observed-model"));
    assert_eq!(row.observed_harness.as_deref(), Some("observed-harness"));
    assert_eq!(
        row.observed_composition.as_deref(),
        Some("observed-composition")
    );

    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                model: Some("requested-model".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        1
    );
    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                model: Some("observed-model".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        0
    );
    assert_eq!(
        list_attempts(
            &db,
            &AttemptListFilter {
                observed_model: Some("observed-model".to_string()),
                observed_harness: Some("observed-harness".to_string()),
                observed_composition: Some("observed-composition".to_string()),
                ..AttemptListFilter::default()
            }
        )
        .unwrap()
        .attempts
        .len(),
        1
    );
}
#[test]
fn list_preserves_fractional_millisecond_bounds_and_order() {
    let root = scratch("fractional-time");
    let db = root.join("ledger.sqlite");
    for millis in ["900", "500", "100"] {
        let mut registration = registration(&root);
        registration.identity.attempt_id = format!("attempt-{millis}");
        registration.identity.idempotency_key = format!("key-{millis}");
        register_attempt(&db, &registration).unwrap();
        let mut outcome = completed(&root);
        outcome.started_at = Some(format!("1970-01-01T00:00:00.{millis}Z"));
        finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    }
    let bounded = list_attempts(
        &db,
        &AttemptListFilter {
            from_unix_ms: Some(500),
            until_unix_ms: Some(900),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(
        bounded
            .attempts
            .iter()
            .map(|attempt| attempt.attempt_id.as_str())
            .collect::<Vec<_>>(),
        vec!["attempt-900", "attempt-500"]
    );
    let exact = list_attempts(
        &db,
        &AttemptListFilter {
            from_unix_ms: Some(900),
            until_unix_ms: Some(900),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(exact.attempts[0].attempt_id, "attempt-900");
    let lower = list_attempts(
        &db,
        &AttemptListFilter {
            until_unix_ms: Some(100),
            ..AttemptListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(lower.attempts[0].attempt_id, "attempt-100");
}

#[test]
fn sanitized_identity_digests_match_and_storage_redacts_named_credentials() {
    let root = scratch("secret-identity");
    let db = root.join("ledger.sqlite");
    let keys = [
        "OPENROUTER_API_KEY",
        "x-api-key",
        "api-key",
        "access-token",
        "auth-token",
        "client_secret",
        "private_key",
        "cookie",
        "authorization",
        "password",
        "secret",
        "token",
    ];
    let nested_first = serde_json::json!({
        "credential_env": "OPENROUTER_API_KEY",
        "credential_value": "alpha-credential",
        "secret_value": "alpha-secret",
        "api_key_value": "alpha-api-key",
        "token_value": "alpha-token",
        "password_value": "alpha-password",
        "authorization_value": "alpha-authorization",
        "access_key": "alpha-access-key",
        "secret_key": "alpha-secret-key",
        "credential": "alpha-credential-name",
        "credentials": "alpha-credentials",
        "monkey": "alpha-safe"
    });
    let nested_second = serde_json::json!({
        "credential_env": "OPENROUTER_API_KEY",
        "credential_value": "beta-credential",
        "secret_value": "beta-secret",
        "api_key_value": "beta-api-key",
        "token_value": "beta-token",
        "password_value": "beta-password",
        "authorization_value": "beta-authorization",
        "access_key": "beta-access-key",
        "secret_key": "beta-secret-key",
        "credential": "beta-credential-name",
        "credentials": "beta-credentials",
        "monkey": "alpha-safe"
    });
    let mut first_values = keys
        .iter()
        .map(|key| ((*key).to_string(), Value::String(format!("alpha-{key}"))))
        .collect::<Map<_, _>>();
    first_values.insert("adapter".to_string(), nested_first);
    let mut second_values = keys
        .iter()
        .map(|key| ((*key).to_string(), Value::String(format!("beta-{key}"))))
        .collect::<Map<_, _>>();
    second_values.insert("adapter".to_string(), nested_second);
    let mut first = registration(&root);
    first.definition.definition = Value::Object(first_values.clone());
    first.treatment.requested = Value::Object(first_values);
    let mut second = first.clone();
    second.identity.attempt_id = "attempt-2".to_string();
    second.identity.idempotency_key = "key-2".to_string();
    second.definition.definition = Value::Object(second_values.clone());
    second.treatment.requested = Value::Object(second_values);
    let first_row = register_attempt(&db, &first).unwrap();
    let second_row = register_attempt(&db, &second).unwrap();
    assert_eq!(first_row.definition_digest, second_row.definition_digest);
    assert_eq!(first_row.treatment_digest, second_row.treatment_digest);
    let conn = Connection::open(&db).unwrap();
    let definition_json: String = conn
        .query_row(
            "SELECT definition_json FROM eval_definitions WHERE definition_digest = ?1",
            params![first_row.definition_digest],
            |row| row.get(0),
        )
        .unwrap();
    let treatment_json: String = conn
        .query_row(
            "SELECT requested_json FROM eval_treatments WHERE treatment_digest = ?1",
            params![first_row.treatment_digest],
            |row| row.get(0),
        )
        .unwrap();
    for raw in [definition_json, treatment_json] {
        let value: Value = serde_json::from_str(&raw).unwrap();
        for key in keys {
            assert_eq!(
                value.get(key),
                Some(&Value::String("[REDACTED]".to_string()))
            );
        }
        assert_eq!(value["adapter"]["credential_env"], "OPENROUTER_API_KEY");
        assert_eq!(value["adapter"]["monkey"], "alpha-safe");
        for key in [
            "credential_value",
            "secret_value",
            "api_key_value",
            "token_value",
            "password_value",
            "authorization_value",
            "access_key",
            "secret_key",
            "credential",
            "credentials",
        ] {
            assert_eq!(
                value["adapter"][key], "[REDACTED]",
                "nested key {key} must be redacted"
            );
        }
    }
}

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
fn stale_unclaimed_registration_becomes_canonical_lost_record() {
    let root = scratch("canonical-stale-loss");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, 1).unwrap(), 1);
    let conn = Connection::open(&db).unwrap();
    let (
        status,
        outcome,
        quality_eligible,
        failure_class,
        failure_code,
        retryable,
        record_digest,
        raw,
    ): (String, String, i64, String, String, i64, String, String) = conn
        .query_row(
            "SELECT status, outcome, quality_eligible, failure_class,
                    failure_code, retryable, record_digest, record_json
             FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .unwrap();
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        (status, outcome, quality_eligible),
        ("lost".to_string(), "unknown".to_string(), 0)
    );
    assert_eq!(
        (failure_class, failure_code, retryable),
        ("infrastructure".to_string(), "stale_attempt".to_string(), 1)
    );
    for flat in [
        "status",
        "outcome",
        "quality_eligible",
        "failure_class",
        "failure_code",
        "retryable",
    ] {
        assert!(record.get(flat).is_none(), "{flat} must not be duplicated");
    }
    assert_eq!(record["terminal"]["status"], "lost");
    assert_eq!(record["terminal"]["outcome"], "unknown");
    assert_eq!(record["terminal"]["quality_eligible"], false);
    assert_eq!(record["terminal"]["failure_class"], "infrastructure");
    assert_eq!(record["terminal"]["failure_code"], "stale_attempt");
    assert_eq!(record["terminal"]["retryable"], true);
    assert_eq!(record["artifacts"], serde_json::json!([]));
    assert_eq!(
        canonical_json(&record, "lost attempt record").unwrap().1,
        record_digest
    );

    let (sequence, event_status, detail): (i64, String, String) = conn
        .query_row(
            "SELECT sequence, status, detail_json FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'lost'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(sequence, 1);
    assert_eq!(event_status, "lost");
    assert_eq!(
        detail["record_digest"].as_str(),
        Some(record_digest.as_str())
    );
    assert_eq!(detail["outcome"], "unknown");
    assert_eq!(detail["quality_eligible"], false);
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(report.ok, "{:?}", report.corrupt_records);
}

#[test]
fn renewed_execution_lease_excludes_live_attempt_from_stale_reconciliation() {
    let root = scratch("renewed-live-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let claimed = claim_registered_attempt(&db, &registration, 60_000).unwrap();
    assert!(claimed.execution_claimed);
    let initial_expiry: i64 = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT json_extract(detail_json, '$.lease_expires_at_unix_ms')
             FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'executing'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    assert!(renew_attempt_execution(&db, &registration, 120_000).unwrap());
    let conn = Connection::open(&db).unwrap();
    let renewed_expiry: i64 = conn
        .query_row(
            "SELECT json_extract(detail_json, '$.lease_expires_at_unix_ms')
             FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' AND status = 'executing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(renewed_expiry > initial_expiry);
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 0);
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    assert!(!finalized.reused);
    assert_eq!(finalized.status, "completed");
}

#[test]
fn expired_execution_lease_becomes_one_canonical_lost_transition() {
    let root = scratch("expired-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    let claimed = register_and_claim_attempt(&db, &registration).unwrap();
    assert!(claimed.execution_claimed);
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET detail_json = json_set(
             detail_json,
             '$.lease_expires_at_unix_ms',
             0
         )
         WHERE attempt_id = 'attempt-1' AND status = 'executing'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    assert!(!renew_attempt_execution(&db, &registration, 60_000).unwrap());
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 1);
    let detail = show_attempt(&db, "attempt-1").unwrap();
    assert_eq!(detail.attempt.status, "lost");
    assert_eq!(
        detail.attempt.failure_code.as_deref(),
        Some("stale_attempt")
    );
    let conn = Connection::open(&db).unwrap();
    let statuses = conn
        .prepare(
            "SELECT status FROM eval_attempt_events
             WHERE attempt_id = 'attempt-1' ORDER BY sequence",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        statuses,
        vec![
            "registered".to_string(),
            "executing".to_string(),
            "lost".to_string(),
        ]
    );
    drop(conn);

    let error = finalize_attempt(&db, &registration, &completed(&root), &root)
        .expect_err("expired claim already owns one canonical terminal transition");
    assert!(error
        .to_string()
        .contains("terminal retry conflicts with immutable content"));
}

#[test]
fn legacy_executing_event_without_deadline_expires_instead_of_wedging() {
    let root = scratch("legacy-expired-execution");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_and_claim_attempt(&db, &registration).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET detail_json = json_remove(
                 detail_json,
                 '$.lease_expires_at_unix_ms'
             ),
             created_at_unix_ms = 0
         WHERE attempt_id = 'attempt-1' AND status = 'executing'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    assert_eq!(reconcile_stale_attempts(&db, i64::MAX).unwrap(), 1);
    assert_eq!(
        show_attempt(&db, "attempt-1").unwrap().attempt.status,
        "lost"
    );
}

#[test]
fn canonical_stale_transition_rolls_back_when_attempt_update_is_suppressed() {
    let root = scratch("reconcile-suppressed-update");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER suppress_stale_update BEFORE UPDATE OF record_digest ON eval_attempts
         WHEN OLD.attempt_id = 'attempt-1' AND OLD.status = 'registered'
         BEGIN
             SELECT RAISE(IGNORE);
         END;",
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempts SET updated_at_unix_ms = 0 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);

    let error = reconcile_stale_attempts(&db, 1)
        .expect_err("suppressed canonical transition must fail atomically");
    assert!(
        error
            .to_string()
            .contains("terminal transition changed 0 rows"),
        "{error:#}"
    );
    let conn = Connection::open(&db).unwrap();
    let (status, event_count, lost_events): (String, i64, i64) = conn
        .query_row(
            "SELECT status,
                    (SELECT COUNT(*) FROM eval_attempt_events
                     WHERE attempt_id = 'attempt-1'),
                    (SELECT COUNT(*) FROM eval_attempt_events
                     WHERE attempt_id = 'attempt-1' AND status = 'lost')
             FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "registered");
    assert_eq!(event_count, 1);
    assert_eq!(lost_events, 0);
}
#[test]
fn stale_reconciliation_rejects_database_inside_checkout() {
    let db = std::env::current_dir()
        .unwrap()
        .join("unsafe-stale-reconciliation.sqlite");
    let error =
        reconcile_stale_attempts(&db, 1).expect_err("checkout database path must be rejected");
    assert!(error.to_string().contains("runs/"), "{error:#}");
    assert!(!db.exists());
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

#[test]
fn duplicate_artifact_links_deduplicate_and_conflicts_fail() {
    let root = scratch("artifact-dedupe");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts.push(outcome.artifacts[0].clone());
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert_eq!(finalized.artifacts.len(), 1);

    let mut conflicting_registration = registration.clone();
    conflicting_registration.identity.attempt_id = "attempt-2".to_string();
    conflicting_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &conflicting_registration).unwrap();
    let mut conflicting = completed(&root);
    let mut conflicting_artifact = conflicting.artifacts[0].clone();
    conflicting_artifact.media_type = Some("application/json".to_string());
    conflicting.artifacts.push(conflicting_artifact);
    assert!(
        finalize_attempt(&db, &conflicting_registration, &conflicting, &root)
            .unwrap_err()
            .to_string()
            .contains("conflicting duplicate metadata")
    );
}

#[cfg(not(unix))]
#[test]
fn cas_refuses_unsupported_platform_before_mutation() {
    let root = scratch("cas-unsupported-platform");
    let source = root.join("source");
    let cas = root.join("cas");
    fs::write(&source, b"source").unwrap();

    let error = copy_cas_object(&source, &cas, None, None).unwrap_err();

    assert!(error
        .to_string()
        .contains("CAS operations require Unix descriptor-relative filesystem support"));
    assert!(!cas.exists());
}

#[test]
fn cas_writer_does_not_remove_another_temporary_object() {
    let root = scratch("cas-temp");
    let source = root.join("source.txt");
    let cas = root.join("cas");
    fs::write(&source, b"cas bytes").unwrap();
    let (hash, _) = hash_file(&source).unwrap();
    let object = cas_path(&cas, &hash).unwrap();
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    let other_writer = object.with_file_name(format!(".{}.tmp-{}", &hash[2..], std::process::id()));
    fs::write(&other_writer, b"other writer").unwrap();
    copy_cas_object(&source, &cas, None, None).unwrap();
    assert_eq!(fs::read(&other_writer).unwrap(), b"other writer");
}

#[test]
fn cas_first_hash_ancestry_syncs_only_for_created_entries() {
    let root = scratch("cas-first-hash-ancestry-sync");
    let cas = root.join("cas");
    fs::create_dir_all(&cas).unwrap();
    let outcome = completed(&root);
    let (digest, _) = hash_file(&root.join("evidence.txt")).unwrap();
    let canonical = cas_path(&cas, &digest).unwrap();

    let mut first_created = Vec::new();
    ingest_artifacts(&root, &cas, &outcome.artifacts, &mut first_created).unwrap();
    let mut first_syncs = Vec::new();
    publish_staged_objects_with_sync(&mut first_created, |path| {
        first_syncs.push(path.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        first_syncs,
        vec![
            cas.clone(),
            cas.join("sha256"),
            canonical.parent().unwrap().to_path_buf(),
        ]
    );
    remove_staged_objects(&first_created).unwrap();
    drop(first_created);

    let mut reused = Vec::new();
    ingest_artifacts(&root, &cas, &outcome.artifacts, &mut reused).unwrap();
    let mut reuse_syncs = Vec::new();
    publish_staged_objects_with_sync(&mut reused, |path| {
        reuse_syncs.push(path.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert!(reuse_syncs.is_empty());
    remove_staged_objects(&reused).unwrap();
}

#[test]
fn cas_first_root_syncs_parent_before_staging_descendant() {
    let root = scratch("cas-first-root-sync");
    let cas = root.join("cas");
    let mut syncs = Vec::new();
    ensure_cas_staging_ancestry_with_sync(&cas, |path| {
        syncs.push(path.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(syncs, vec![root, cas]);
}

#[cfg(unix)]
#[test]
fn cas_symlink_ancestry_is_rejected_before_mutation() {
    let root = scratch("cas-symlink-ancestry");
    let source = root.join("source.txt");
    fs::write(&source, b"cas bytes").unwrap();
    let (digest, _) = hash_file(&source).unwrap();

    for entry in ["root", "stage", "sha256", "shard", "object"] {
        let case = root.join(entry);
        let cas = case.join("cas");
        let outside = case.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let object = cas_path(&cas, &digest).unwrap();
        match entry {
            "root" => std::os::unix::fs::symlink(&outside, &cas).unwrap(),
            "stage" => {
                fs::create_dir(&cas).unwrap();
                std::os::unix::fs::symlink(&outside, cas.join(".stage")).unwrap();
            }
            "sha256" => {
                fs::create_dir(&cas).unwrap();
                std::os::unix::fs::symlink(&outside, cas.join("sha256")).unwrap();
            }
            "shard" => {
                fs::create_dir_all(cas.join("sha256")).unwrap();
                std::os::unix::fs::symlink(&outside, object.parent().unwrap()).unwrap();
            }
            "object" => {
                fs::create_dir_all(object.parent().unwrap()).unwrap();
                let replacement = outside.join("replacement");
                fs::write(&replacement, b"concurrent replacement").unwrap();
                std::os::unix::fs::symlink(&replacement, &object).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            copy_cas_object(&source, &cas, None, None).is_err(),
            "{entry} symlink was accepted"
        );
        if entry == "object" {
            assert_eq!(
                fs::read(outside.join("replacement")).unwrap(),
                b"concurrent replacement"
            );
        } else {
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{entry}");
        }
    }
}

#[test]
fn cas_cleanup_preserves_replacement_object_identity() {
    let root = scratch("cas-cleanup-replacement");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let cas = artifacts_root(&db);
    let outcome = completed(&root);
    let mut created = Vec::new();
    let (references, _) = ingest_artifacts(&root, &cas, &outcome.artifacts, &mut created).unwrap();
    publish_staged_objects(&mut created).unwrap();
    remove_staged_objects(&created).unwrap();
    let object = cas_path(&cas, &references[0].sha256).unwrap();
    fs::remove_file(&object).unwrap();
    fs::write(&object, b"concurrent replacement").unwrap();

    cleanup_created_objects(&db, &created).unwrap();

    assert_eq!(fs::read(object).unwrap(), b"concurrent replacement");
}

#[cfg(unix)]
#[test]
fn finalization_publishes_cas_before_waiting_for_writer() {
    let root = scratch("cas-before-writer");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let (ready_sender, ready_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let writer_db = db.clone();
    let writer = thread::spawn(move || {
        let mut conn = Connection::open(writer_db).unwrap();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        ready_sender.send(()).unwrap();
        release_receiver.recv().unwrap();
        tx.commit().unwrap();
    });
    let writer_ready = ready_receiver.recv_timeout(Duration::from_secs(1)).is_ok();
    let artifact = outcome.artifacts[0].path.clone();
    let (digest, _) = hash_file(&root.join(&artifact)).unwrap();
    let canonical = cas_path(&artifacts_root(&db), &digest).unwrap();
    let finalize_db = db.clone();
    let finalize_root = root.clone();
    let finalizer = thread::spawn(move || {
        finalize_attempt(&finalize_db, &registration, &outcome, &finalize_root)
    });
    let published = (0..40).any(|_| {
        if canonical.exists() {
            true
        } else {
            thread::sleep(Duration::from_millis(25));
            false
        }
    });
    release_sender.send(()).unwrap();
    writer.join().unwrap();
    let finalized = finalizer.join().unwrap().unwrap();
    assert!(writer_ready, "held writer did not acquire its transaction");
    assert!(published, "CAS publication waited for the SQLite writer");
    assert!(!finalized.reused);
}

#[test]
fn zero_artifact_finalization_does_not_require_source_root() {
    let root = scratch("zero-artifacts");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts.clear();
    let source_root = root.join("deleted-source-root");
    let finalized = finalize_attempt(&db, &registration, &outcome, &source_root).unwrap();
    assert!(!finalized.reused);
    assert!(finalized.artifacts.is_empty());
}

#[cfg(unix)]
#[test]
fn blocked_artifact_staging_does_not_hold_writer_lock() {
    let root = scratch("staging-writer-lock");
    let db = root.join("ledger.sqlite");
    let fifo = root.join("evidence.fifo");
    let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);

    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.artifacts[0].path = PathBuf::from("evidence.fifo");

    let finalize_db = db.clone();
    let finalize_root = root.clone();
    let finalize_registration = registration.clone();
    let finalizer = thread::spawn(move || {
        finalize_attempt(
            &finalize_db,
            &finalize_registration,
            &outcome,
            &finalize_root,
        )
    });
    thread::sleep(Duration::from_millis(100));

    let mut concurrent = registration.clone();
    concurrent.identity.attempt_id = "attempt-2".to_string();
    concurrent.identity.idempotency_key = "key-2".to_string();
    let concurrent_db = db.clone();
    let (sender, receiver) = mpsc::channel();
    let registrar = thread::spawn(move || {
        sender
            .send(register_attempt(&concurrent_db, &concurrent))
            .unwrap();
    });
    let concurrent_result = receiver.recv_timeout(Duration::from_millis(750));

    let mut writer = OpenOptions::new().write(true).open(&fifo).unwrap();
    writer.write_all(b"durable evidence").unwrap();
    drop(writer);
    let finalized = finalizer.join().unwrap().unwrap();
    registrar.join().unwrap();
    assert!(
        concurrent_result.is_ok(),
        "registration blocked while another attempt staged a FIFO artifact"
    );
    assert!(!finalized.reused);
    let registered = concurrent_result.unwrap().unwrap();
    assert_eq!(registered.attempt_id, "attempt-2");
}

#[cfg(unix)]
#[test]
fn same_digest_rollback_republishes_private_stage_for_winner() {
    let root = scratch("same-digest-rollback");
    let db = root.join("ledger.sqlite");
    let fifo = root.join("evidence.fifo");
    let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);

    let first_registration = registration(&root);
    register_attempt(&db, &first_registration).unwrap();
    let mut second_registration = first_registration.clone();
    second_registration.identity.attempt_id = "attempt-2".to_string();
    second_registration.identity.idempotency_key = "key-2".to_string();
    register_attempt(&db, &second_registration).unwrap();

    let first_outcome = completed(&root);
    let mut second_outcome = first_outcome.clone();
    second_outcome.artifacts[0].path = PathBuf::from("evidence.fifo");
    let (published_sender, published_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let first_db = db.clone();
    let first_root = root.clone();
    let first_thread = thread::spawn(move || {
        finalize_attempt_with(
            &first_db,
            &first_registration,
            &first_outcome,
            &first_root,
            move |_| {
                published_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                Err(anyhow::anyhow!("forced rollback"))
            },
        )
    });
    published_receiver
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    let second_db = db.clone();
    let second_root = root.clone();
    let second_thread = thread::spawn(move || {
        finalize_attempt(
            &second_db,
            &second_registration,
            &second_outcome,
            &second_root,
        )
    });
    let mut writer = OpenOptions::new().write(true).open(&fifo).unwrap();
    writer.write_all(b"durable evidence").unwrap();
    drop(writer);
    thread::sleep(Duration::from_millis(100));
    release_sender.send(()).unwrap();

    let first_error = first_thread.join().unwrap().unwrap_err();
    assert!(first_error.to_string().contains("forced rollback"));
    let second = second_thread.join().unwrap().unwrap();
    verify_artifact_references(&artifacts_root(&db), &second.artifacts).unwrap();
}

#[test]
fn terminal_replay_uses_persisted_artifacts_after_source_deletion() {
    let root = scratch("terminal-replay");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let first = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    let second = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    assert!(second.reused);
    assert_eq!(second.record_digest, first.record_digest);
    assert_eq!(second.artifacts, first.artifacts);
    let mut conflict = outcome;
    conflict.outcome = "fail".to_string();
    conflict.score.point = Some(0.0);
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
}
#[test]
fn terminal_replay_rejects_deleted_cas_object() {
    let root = scratch("terminal-replay-missing-cas");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let cas_object = cas_path(&artifacts_root(&db), &finalized.artifacts[0].sha256).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    fs::remove_file(&cas_object).unwrap();
    let error = finalize_attempt(&db, &registration, &outcome, &root).unwrap_err();
    assert!(error.to_string().contains("verifying stored artifact"));
}

#[test]
fn terminal_replay_rejects_corrupt_cas_object() {
    let root = scratch("terminal-replay-corrupt-cas");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let cas_object = cas_path(&artifacts_root(&db), &finalized.artifacts[0].sha256).unwrap();
    fs::remove_file(root.join("evidence.txt")).unwrap();
    fs::write(&cas_object, b"corrupt terminal replay").unwrap();
    let error = finalize_attempt(&db, &registration, &outcome, &root).unwrap_err();
    assert!(error.to_string().contains("verifying stored artifact"));
    assert!(error.to_string().contains("corrupt"));
}

#[test]
fn manifest_replay_reuses_verified_cas_when_source_is_deleted() {
    let (_root, db, source_root, manifest_path, cas_object) =
        manifest_replay_fixture("manifest-replay");
    fs::remove_dir_all(&source_root).unwrap();
    let report = import_manifest(&db, &manifest_path, &source_root).unwrap();
    assert_eq!(report.reused, 1);
    assert!(cas_object.exists());
}

#[test]
fn manifest_replay_rejects_corrupt_cas_when_source_is_deleted() {
    let (_root, db, source_root, manifest_path, cas_object) =
        manifest_replay_fixture("manifest-replay-corrupt");
    fs::remove_dir_all(&source_root).unwrap();
    fs::write(&cas_object, b"corrupt replay evidence").unwrap();
    let error = import_manifest(&db, &manifest_path, &source_root).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("CAS object"), "{message}");
    assert!(message.contains("corrupt"), "{message}");
}

#[test]
fn manifest_replay_rejects_missing_cas_when_source_is_deleted() {
    let (_root, db, source_root, manifest_path, cas_object) =
        manifest_replay_fixture("manifest-replay-missing");
    fs::remove_dir_all(&source_root).unwrap();
    fs::remove_file(&cas_object).unwrap();
    let error = import_manifest(&db, &manifest_path, &source_root).unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("canonical CAS object") && message.contains("missing"),
        "{message}"
    );
}

#[test]
fn malformed_sqlite_cas_digest_is_reported_without_path_panic() {
    let root = scratch("malformed-cas");
    let db = root.join("ledger.sqlite");
    let cas = root.join("cas");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO eval_artifacts(sha256, size_bytes, media_type, cas_uri, created_at_unix_ms)
             VALUES ('not-a-digest', 0, 'text/plain', 'cas://sha256/not-a-digest', 0)",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_objects
        .iter()
        .any(|entry| entry.contains("not-a-digest")));
    let out = root.join("backup");
    assert!(backup(&db, &cas, &out).is_err());
    assert!(!out.exists());
    assert!(!fs::read_dir(&root).unwrap().flatten().any(|entry| entry
        .file_name()
        .to_string_lossy()
        .starts_with(".backup.staging-")));
}
#[test]
fn backup_stage_paths_are_unique_for_same_destination() {
    let root = scratch("backup-stage-unique");
    let out = root.join("backup");
    let first = backup_stage_path(&root, &out);
    let second = backup_stage_path(&root, &out);
    assert_ne!(first, second);
    assert_eq!(first.parent(), Some(root.as_path()));
    assert_eq!(second.parent(), Some(root.as_path()));
}

#[test]
fn manifest_treatment_aliases_and_definition_metadata_are_unambiguous() {
    let root = scratch("manifest-identity");
    let db = root.join("ledger.sqlite");
    fs::write(root.join("evidence.txt"), b"evidence").unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [
            {"eval_id":"eval-a","definition":{"x":1}},
            {"eval_id":"eval-b","definition":{"x":1}}
        ],
        "treatments": [
            {"name":"alias-a","requested":{"model_name":"model"}},
            {"name":"alias-b","requested":{"model_name":"model"}}
        ],
        "attempts": [
            {"attempt_id":"a","idempotency_key":"ka","definition":"eval-a","treatment":"alias-a","source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,"score":{"successes":1,"sample_size":1,"point":1.0},"artifacts":[{"kind":"evidence","path":"evidence.txt"}]},
            {"attempt_id":"b","idempotency_key":"kb","definition":"eval-b","treatment":"alias-b","source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,"score":{"successes":1,"sample_size":1,"point":1.0},"artifacts":[{"kind":"evidence","path":"evidence.txt"}]}
        ]
    });
    let manifest_path = root.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let report = import_manifest(&db, &manifest_path, &root).unwrap();
    assert_eq!(report.imported, 2);
    let conn = Connection::open(&db).unwrap();
    let treatment_count: i64 = conn
        .query_row("SELECT count(*) FROM eval_treatments", [], |row| row.get(0))
        .unwrap();
    assert_eq!(treatment_count, 1);
}
#[test]
fn manifest_definition_round_trips_and_imports() {
    let root = scratch("manifest-definition");
    let db = root.join("ledger.sqlite");
    let definition_wire = serde_json::json!({
        "eval_id": "manifest-eval",
        "definition": {"prompt": "stable"}
    });
    let definition: NormalizedDefinition = serde_json::from_value(definition_wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&definition).unwrap(), definition_wire);
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [definition_wire],
        "treatments": [{"name":"default","requested":{"model_name":"model"}}],
        "attempts": [{
            "attempt_id":"manifest-attempt",
            "idempotency_key":"manifest-key",
            "definition":"manifest-eval",
            "treatment":"default",
            "source":"test",
            "benchmark_id":"bench",
            "status":"invalid",
            "outcome":"unknown",
            "quality_eligible":false,
            "failure_class":"infrastructure",
            "failure_code":"manifest_regression"
        }]
    });
    let manifest_path = root.join("manifest.json");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let report = import_manifest(&db, &manifest_path, &root).unwrap();
    assert_eq!(report.imported, 1);
    assert_eq!(
        show_attempt(&db, "manifest-attempt").unwrap().definition,
        serde_json::json!({"prompt":"stable"})
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn restore_refuses_unsupported_platform_before_mutation() {
    let root = scratch("restore-unsupported-platform");
    let db = root.join("ledger.sqlite");
    let artifacts = root.join("artifacts");

    let error = restore(&root.join("backup"), &db, &artifacts).unwrap_err();

    assert_eq!(
        error.to_string(),
        "ledger restore is supported only on Linux"
    );
    assert!(!db.exists());
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_overlapping_targets_before_staging() {
    let root = scratch("restore-overlap");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();

    let equal = root.join("equal");
    assert!(restore(&backup_dir, &equal, &equal).is_err());
    assert!(!equal.exists());
    let nested = root.join("nested");
    assert!(restore(&backup_dir, &nested.join("ledger.sqlite"), &nested).is_err());
    assert!(!nested.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_artifact_target_race_preserves_concurrent_winner() {
    let root = scratch("restore-artifact-target-race");
    let db_stage = root.join("db-stage");
    let artifacts_stage = root.join("artifacts-stage");
    let staged_db = db_stage.join("ledger.sqlite");
    let staged_artifacts = artifacts_stage.join("artifacts");
    let db_target = root.join("ledger.sqlite");
    let artifacts_target = root.join("artifacts");
    fs::create_dir_all(&db_stage).unwrap();
    fs::create_dir_all(&staged_artifacts).unwrap();
    fs::write(&staged_db, b"restored database").unwrap();
    let error = install_restore_targets_selected_with_hooks(
        &staged_db,
        &staged_artifacts,
        &db_target,
        &artifacts_target,
        (false, true),
        || {
            fs::create_dir(&artifacts_target).unwrap();
            fs::write(artifacts_target.join("winner"), b"concurrent winner").unwrap();
        },
        || {},
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("installing restored artifact tree"));
    assert_eq!(
        fs::read(artifacts_target.join("winner")).unwrap(),
        b"concurrent winner"
    );
    assert!(!db_target.exists());
    assert!(!db_stage.exists());
    assert!(!artifacts_stage.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rollback_preserves_concurrent_artifact_replacement() {
    let root = scratch("restore-rollback-replacement");
    let db_stage = root.join("db-stage");
    let artifacts_stage = root.join("artifacts-stage");
    let staged_db = db_stage.join("ledger.sqlite");
    let staged_artifacts = artifacts_stage.join("artifacts");
    let db_target = root.join("ledger.sqlite");
    let artifacts_target = root.join("artifacts");
    let displaced = root.join("restore-owned-artifacts");
    fs::create_dir_all(&db_stage).unwrap();
    fs::create_dir_all(&staged_artifacts).unwrap();
    fs::write(&staged_db, b"restored database").unwrap();
    fs::write(staged_artifacts.join("object"), b"restored artifact").unwrap();

    let error = install_restore_targets_selected_with_hooks(
        &staged_db,
        &staged_artifacts,
        &db_target,
        &artifacts_target,
        (true, true),
        || {},
        || {
            fs::rename(&artifacts_target, &displaced).unwrap();
            fs::create_dir(&artifacts_target).unwrap();
            fs::write(artifacts_target.join("winner"), b"concurrent replacement").unwrap();
            fs::create_dir(&db_target).unwrap();
        },
    )
    .unwrap_err();

    assert!(error.to_string().contains("installing restored database"));
    assert_eq!(
        fs::read(artifacts_target.join("winner")).unwrap(),
        b"concurrent replacement"
    );
    assert_eq!(
        fs::read(displaced.join("object")).unwrap(),
        b"restored artifact"
    );
}

#[test]
fn identical_manifest_import_reuses_terminal_attempt() {
    let root = scratch("import-reuse");
    let db = root.join("ledger.sqlite");
    fs::write(root.join("evidence.txt"), b"evidence").unwrap();
    let manifest = serde_json::json!({
        "schema_version": IMPORT_SCHEMA,
        "definitions": [{"eval_id":"eval","definition":{"x":1}}],
        "treatments": [{"name":"default","requested":{"model_name":"model","harness_name":"harness"}}],
        "attempts": [{
            "attempt_id":"a","idempotency_key":"k","definition":"eval","treatment":"default",
            "source":"test","benchmark_id":"b","status":"completed","outcome":"pass","quality_eligible":true,
            "score":{"metric":"pass_rate","successes":1,"sample_size":1,"point":1.0},
            "artifacts":[{"kind":"evidence","path":"evidence.txt","media_type":"text/plain"}]
        }]
    });
    let path = root.join("manifest.json");
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let first = import_manifest(&db, &path, &root).unwrap();
    let second = import_manifest(&db, &path, &root).unwrap();
    assert_eq!(first.imported, 1);
    assert_eq!(second.reused, 1);
}

#[test]
fn conflicting_terminal_retry_is_rejected() {
    let root = scratch("conflict");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let first = completed(&root);
    finalize_attempt(&db, &registration, &first, &root).unwrap();
    let mut conflict = first;
    conflict.outcome = "fail".to_string();
    assert!(finalize_attempt(&db, &registration, &conflict, &root).is_err());
}

#[test]
fn cas_uri_lookup_and_corruption_are_visible_to_verify() {
    let root = scratch("cas-verify");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let uri = finalized.artifacts[0].cas_uri.clone();
    let resolved = resolve_artifact_uri(&db, &cas, &uri).unwrap();
    assert!(resolved.exists());
    fs::write(&resolved, b"corrupted").unwrap();
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert_eq!(report.corrupt_objects.len(), 1);
}

#[cfg(unix)]
#[test]
fn referenced_cas_symlink_is_rejected_by_resolution_and_verification() {
    let root = scratch("cas-referenced-symlink");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let uri = finalized.artifacts[0].cas_uri.clone();
    let object = resolve_artifact_uri(&db, &cas, &uri).unwrap();
    let replacement = root.join("replacement");
    fs::write(&replacement, b"durable evidence").unwrap();
    fs::remove_file(&object).unwrap();
    std::os::unix::fs::symlink(&replacement, &object).unwrap();

    assert!(resolve_artifact_uri(&db, &cas, &uri).is_err());
    let report = verify(&db, Some(&cas)).unwrap();
    assert!(!report.ok);
    assert_eq!(report.corrupt_objects.len(), 1);
}

#[test]
fn verify_hashes_the_persisted_record_bytes_with_floating_point_scores() {
    let root = scratch("verify-floating-record");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let mut outcome = completed(&root);
    outcome.score.successes = Some(1);
    outcome.score.sample_size = Some(2);
    outcome.score.point = Some(0.5);
    outcome.score.lower = Some(0.09452865480086614);
    outcome.score.upper = Some(0.9054713451991339);
    finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(report.ok, "{:?}", report.corrupt_records);
}
#[test]
fn verify_rejects_definition_digest_tampering() {
    let root = scratch("verify-definition-tamper");
    let db = root.join("ledger.sqlite");
    let registered = register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_definitions SET definition_json = ?1 WHERE definition_digest = ?2",
        params![
            serde_json::json!({"tampered":true}).to_string(),
            registered.definition_digest
        ],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("definition") && finding.contains("mismatch")));
}

#[test]
fn verify_rejects_treatment_digest_tampering() {
    let root = scratch("verify-treatment-tamper");
    let db = root.join("ledger.sqlite");
    let registered = register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_treatments SET requested_json = ?1 WHERE treatment_digest = ?2",
        params![
            serde_json::json!({"tampered":true}).to_string(),
            registered.treatment_digest
        ],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("treatment") && finding.contains("mismatch")));
}

#[test]
fn verify_rejects_record_json_digest_tampering() {
    let root = scratch("verify-record-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET record_json = ?1 WHERE attempt_id = 'attempt-1'",
        params![serde_json::json!({"tampered":true}).to_string()],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("attempt attempt-1") && finding.contains("record digest")));
}

#[test]
fn verify_rejects_recomputed_contradictory_record_envelope() {
    let root = scratch("verify-envelope-identity-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: Value = serde_json::from_str(&raw).unwrap();
    record["source"] = Value::String("tampered-source".to_string());
    let (record, digest) = super::model::canonical_json(&record, "test record").unwrap();
    conn.execute(
        "UPDATE eval_attempts SET record_json = ?1, record_digest = ?2
         WHERE attempt_id = 'attempt-1'",
        params![serde_json::to_string(&record).unwrap(), digest],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("envelope source")));
}

#[test]
fn verify_rejects_deleted_registration_event() {
    let root = scratch("verify-event-delete");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM eval_attempt_events WHERE attempt_id = 'attempt-1' AND sequence = 0",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(
        report
            .corrupt_records
            .iter()
            .any(|finding| finding.contains("first lifecycle event")
                || finding.contains("contiguous"))
    );
}

#[test]
fn verify_rejects_reordered_lifecycle_events() {
    let root = scratch("verify-event-reorder");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET sequence = sequence + 2 WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE eval_attempt_events
         SET sequence = CASE sequence WHEN 2 THEN 1 WHEN 3 THEN 0 ELSE sequence END
         WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("first lifecycle event")
            || finding.contains("after a terminal")));
}

#[test]
fn verify_rejects_contradictory_terminal_event_detail() {
    let root = scratch("verify-event-contradiction");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let finalized = finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET detail_json = ?1
         WHERE attempt_id = 'attempt-1' AND status = 'completed'",
        params![serde_json::json!({
            "record_digest": finalized.record_digest,
            "outcome": "fail",
            "quality_eligible": true,
        })
        .to_string()],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("terminal event") && finding.contains("does not match")));
}

#[test]
fn verify_and_show_reject_malformed_event_detail() {
    let root = scratch("verify-event-malformed");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempt_events SET detail_json = '{' WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    drop(conn);
    let show_error = show_attempt(&db, "attempt-1").unwrap_err();
    assert!(format!("{show_error:#}").contains("event detail"));
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("invalid detail JSON")));
}

#[test]
fn verify_rejects_negative_size_for_empty_cas_object() {
    let root = scratch("verify-negative-empty-artifact");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    let outcome = completed(&root);
    fs::write(root.join("evidence.txt"), b"").unwrap();
    let finalized = finalize_attempt(&db, &registration, &outcome, &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_artifacts SET size_bytes = -1 WHERE sha256 = ?1",
        params![finalized.artifacts[0].sha256],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_objects
        .iter()
        .any(|finding| finding.contains("artifact size is negative")));
}

#[test]
fn verify_rejects_recomputed_registered_projection_tampering() {
    let root = scratch("verify-registered-projection-tamper");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM eval_attempts WHERE attempt_id = 'attempt-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: Value = serde_json::from_str(&raw).unwrap();
    record["failure_class"] = Value::String("infrastructure".to_string());
    let (record, digest) = super::model::canonical_json(&record, "test record").unwrap();
    conn.execute(
        "UPDATE eval_attempts
         SET failure_class = 'infrastructure', record_json = ?1, record_digest = ?2
         WHERE attempt_id = 'attempt-1'",
        params![serde_json::to_string(&record).unwrap(), digest],
    )
    .unwrap();
    drop(conn);

    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("invalid record envelope")));
}

#[test]
fn verify_rejects_attempt_projection_tampering() {
    let root = scratch("verify-projection-tamper");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE eval_attempts SET status = 'failed' WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("terminal projection does not match record JSON")));
}

#[test]
fn verify_rejects_linked_artifact_set_tampering() {
    let root = scratch("verify-artifact-link-tamper");
    let db = root.join("ledger.sqlite");
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "DELETE FROM eval_attempt_artifacts WHERE attempt_id = 'attempt-1'",
        [],
    )
    .unwrap();
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(report
        .corrupt_records
        .iter()
        .any(|finding| finding.contains("linked artifact set")));
}

#[test]
fn verify_rejects_foreign_key_violation_inserted_with_checks_off() {
    let root = scratch("verify-foreign-key");
    let db = root.join("ledger.sqlite");
    register_attempt(&db, &registration(&root)).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO eval_attempt_artifacts(attempt_id, kind, sha256, source_name, required)
         VALUES ('missing-attempt', 'broken', '0000000000000000000000000000000000000000000000000000000000000000', NULL, 1)",
        [],
    )
    .unwrap();
    drop(conn);
    let report = verify(&db, Some(&artifacts_root(&db))).unwrap();
    assert!(!report.ok);
    assert!(!report.foreign_key_violations.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn online_backup_and_clean_restore_preserve_attempts() {
    let root = scratch("backup-restore");
    let db = root.join("ledger.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    assert!(verify(&db, Some(&cas)).unwrap().ok);
    let mut writer = Connection::open(&db).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    let pending = writer.transaction().unwrap();
    pending
            .execute(
                "UPDATE eval_attempts SET updated_at_unix_ms = updated_at_unix_ms + 1 WHERE attempt_id = ?1",
                params!["attempt-1"],
            )
            .unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();
    pending.commit().unwrap();
    let restored = root.join("restored");
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap();
    assert_eq!(report.attempts, 1);
    assert!(
        verify(
            &restored.join("ledger.sqlite"),
            Some(&restored.join("artifacts")),
        )
        .unwrap()
        .ok
    );
    assert_eq!(
        show_attempt(&restored.join("ledger.sqlite"), "attempt-1")
            .unwrap()
            .artifacts
            .len(),
        1
    );
}
#[cfg(target_os = "linux")]
fn restore_fixture(name: &str) -> (PathBuf, PathBuf, BackupManifest) {
    let root = scratch(name);
    let db = root.join("source.sqlite");
    let cas = artifacts_root(&db);
    let registration = registration(&root);
    register_attempt(&db, &registration).unwrap();
    finalize_attempt(&db, &registration, &completed(&root), &root).unwrap();
    let backup_dir = root.join("backup");
    backup(&db, &cas, &backup_dir).unwrap();
    let (manifest, _) = load_backup(&backup_dir).unwrap();
    (root, backup_dir, manifest)
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_parent_traversal_and_preserves_aliased_victim() {
    let (root, backup_dir, _) = restore_fixture("restore-parent-traversal-victim");
    let alias = root.join("alias");
    fs::create_dir(&alias).unwrap();
    let victim = root.join("victim.sqlite");
    fs::write(&victim, b"victim bytes").unwrap();
    let artifacts = root.join("traversal-target").join("artifacts");

    let error = restore(
        &backup_dir,
        &alias.join("..").join("victim.sqlite"),
        &artifacts,
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("parent traversal"));
    assert_eq!(fs::read(&victim).unwrap(), b"victim bytes");
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_symlinked_target_ancestry() {
    let (root, backup_dir, _) = restore_fixture("restore-symlink-ancestry");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&victim, &alias).unwrap();
    let artifacts = root.join("restored").join("artifacts");

    let error = restore(&backup_dir, &alias.join("ledger.sqlite"), &artifacts).unwrap_err();

    assert!(format!("{error:#}").contains("symlink or non-directory ancestry"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!victim.join("ledger.sqlite").exists());
    assert!(!artifacts.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retries_owned_stage_directory_collision_without_removing_it() {
    let (root, backup_dir, _) = restore_fixture("restore-stage-collision-owned");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");
    let mut first = true;
    let mut collision = None;

    restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        |db_stage, _| {
            if first {
                fs::create_dir(db_stage).unwrap();
                fs::write(db_stage.join("owner"), b"preexisting").unwrap();
                collision = Some(db_stage.to_path_buf());
                first = false;
            }
        },
        |_| {},
        || {},
        || {},
    )
    .unwrap();

    assert_eq!(
        fs::read(collision.unwrap().join("owner")).unwrap(),
        b"preexisting"
    );
    assert!(db_target.is_file());
    assert!(artifacts_target.is_dir());
}
#[cfg(target_os = "linux")]
#[test]
fn restore_refuses_stage_symlink_and_preserves_its_victim() {
    let (root, backup_dir, _) = restore_fixture("restore-stage-symlink-victim");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let mut first = true;
    let mut created_db_stage = None;
    let mut collision = None;

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        |db_stage, artifacts_stage| {
            if first {
                std::os::unix::fs::symlink(&victim, artifacts_stage).unwrap();
                created_db_stage = Some(db_stage.to_path_buf());
                collision = Some(artifacts_stage.to_path_buf());
                first = false;
            }
        },
        |_| {},
        || {},
        || {},
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("restore staging path"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!created_db_stage.unwrap().exists());
    assert!(fs::symlink_metadata(collision.unwrap())
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!db_target.exists());
    assert!(!artifacts_target.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_rejects_staged_database_manifest_mismatch() {
    let (root, backup_dir, _) = restore_fixture("restore-staged-manifest-mismatch");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        |_, _| {},
        |staged_db| fs::write(staged_db, b"corrupt staged database").unwrap(),
        || {},
        || {},
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("staged restore database does not match"));
    assert!(!db_target.exists());
    assert!(!artifacts_target.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_install_race_preserves_concurrent_database_winner() {
    let (root, backup_dir, _) = restore_fixture("restore-outer-install-race");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        |_, _| {},
        |_| {},
        || fs::write(&db_target, b"concurrent winner").unwrap(),
        || {},
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("installing restored database"));
    assert_eq!(fs::read(&db_target).unwrap(), b"concurrent winner");
    assert!(artifacts_target.is_dir());
}
#[cfg(target_os = "linux")]
#[test]
fn restore_staging_roots_follow_their_destination_parents() {
    let root = scratch("restore-stage-parents");
    let db_parent = root.join("db-parent");
    let artifacts_parent = root.join("artifacts-parent");
    fs::create_dir_all(&db_parent).unwrap();
    fs::create_dir_all(&artifacts_parent).unwrap();
    let (db_stage, artifacts_stage) =
        super::maintenance::restore_stage_paths(&db_parent, &artifacts_parent);
    assert_eq!(db_stage.parent(), Some(db_parent.as_path()));
    assert_eq!(artifacts_stage.parent(), Some(artifacts_parent.as_path()));
    assert_ne!(db_stage.parent(), artifacts_stage.parent());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_after_crash_between_atomic_artifacts_and_database_finishes() {
    let (root, backup_dir, _) = restore_fixture("restore-partial-crash-resume");
    let restored = root.join("restored");
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        restore_with_install_hook(
            &backup_dir,
            &db_target,
            &artifacts_target,
            |_, _| {},
            |_| {},
            || {},
            || panic!("simulated restore crash"),
        )
    }));
    assert!(interrupted.is_err());
    assert!(!db_target.exists());
    assert!(artifacts_target.is_dir());

    let report = restore(&backup_dir, &db_target, &artifacts_target).unwrap();
    assert_eq!(report.attempts, 1);
    assert!(verify(&db_target, Some(&artifacts_target)).unwrap().ok);
}

#[cfg(target_os = "linux")]
#[test]
fn restore_parent_replacement_never_redirects_installation() {
    let (root, backup_dir, _) = restore_fixture("restore-parent-replacement");
    let restored = root.join("restored");
    let displaced = root.join("displaced");
    let victim = root.join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("owner"), b"victim").unwrap();
    let db_target = restored.join("ledger.sqlite");
    let artifacts_target = restored.join("artifacts");

    let error = restore_with_install_hook(
        &backup_dir,
        &db_target,
        &artifacts_target,
        |_, _| {},
        |_| {},
        || {
            fs::rename(&restored, &displaced).unwrap();
            std::os::unix::fs::symlink(&victim, &restored).unwrap();
        },
        || {},
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("symlink or non-directory ancestry"));
    assert_eq!(fs::read(victim.join("owner")).unwrap(), b"victim");
    assert!(!victim.join("ledger.sqlite").exists());
    assert!(!victim.join("artifacts").exists());
    assert!(displaced.join("ledger.sqlite").is_file());
    assert!(displaced.join("artifacts").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_target_parent_ancestry_syncs_each_created_entry() {
    let root = scratch("restore-parent-sync");
    let target = root
        .join("new-parent")
        .join("nested-parent")
        .join("ledger.sqlite");
    let mut synced = Vec::new();

    create_restore_target_parent_with_sync(&target, |parent| {
        synced.push(parent.to_path_buf());
        Ok(())
    })
    .unwrap();

    assert_eq!(synced, vec![root.clone(), root.join("new-parent")]);
    assert!(target.parent().unwrap().is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_installs_missing_database_after_partial_artifacts() {
    let (root, backup_dir, manifest) = restore_fixture("restore-partial-artifacts");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    let target_artifacts = restored.join("artifacts");
    for artifact in &manifest.artifacts {
        let hash =
            super::model::normalize_digest(&artifact.sha256, "test artifact sha256").unwrap();
        let source = cas_path(&backup_dir.join("artifacts"), &hash).unwrap();
        copy_cas_object(
            &source,
            &target_artifacts,
            Some(&hash),
            Some(artifact.size_bytes),
        )
        .unwrap();
    }
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &target_artifacts,
    )
    .unwrap();
    assert_eq!(report.attempts, 1);
    assert!(restored.join("ledger.sqlite").is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_installs_missing_artifacts_after_partial_database() {
    let (root, backup_dir, _manifest) = restore_fixture("restore-partial-database");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    fs::copy(
        backup_dir.join("ledger.sqlite"),
        restored.join("ledger.sqlite"),
    )
    .unwrap();
    let report = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap();
    assert_eq!(report.artifacts, 1);
    assert!(restored.join("artifacts").is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn restore_retry_rejects_unrelated_existing_database() {
    let (root, backup_dir, _manifest) = restore_fixture("restore-mismatch");
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    fs::write(restored.join("ledger.sqlite"), b"unrelated target").unwrap();
    let error = restore(
        &backup_dir,
        &restored.join("ledger.sqlite"),
        &restored.join("artifacts"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("does not match backup"));
    assert!(!restored.join("artifacts").exists());
}
