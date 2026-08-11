use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use super::artifacts::{cas_path, hash_file};
use super::*;

pub(super) fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("crucible-ledger-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

pub(super) fn registration(_root: &Path) -> AttemptRegistration {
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

pub(super) fn completed(root: &Path) -> TerminalOutcome {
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
pub(super) fn manifest_replay_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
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
