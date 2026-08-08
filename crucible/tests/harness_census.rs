use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::Connection;
use serde_json::Value;
use sha2::Digest;

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runner-exchange-census")
}

fn run_ingest(
    root: &Path,
    db: &Path,
    trial: &Path,
    result: &Path,
    grader: Option<&Path>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crucible"));
    command
        .args(["runner-exchange", "ingest-harbor"])
        .args(["--root", root.to_str().unwrap()])
        .args(["--request", root.join("request.json").to_str().unwrap()])
        .args(["--result", result.to_str().unwrap()])
        .args(["--trial", trial.to_str().unwrap()])
        .args(["--db", db.to_str().unwrap(), "--json"]);
    if let Some(grader) = grader {
        command.args(["--grader", grader.to_str().unwrap()]);
    }
    command
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .output()
        .expect("run census ingest")
}

fn variant_root(
    source: &Path,
    name: &str,
    trial_name: &str,
    trial_id: &str,
    run_id: &str,
) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "crucible-harness-census-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("evidence")).unwrap();
    for file in ["request.json", "result.json", "grader.json"] {
        fs::copy(source.join(file), root.join(file)).unwrap();
    }
    fs::copy(source.join(trial_name), root.join("trial.json")).unwrap();
    for file in ["evidence/final-state.txt", "evidence/transcript.jsonl"] {
        fs::copy(source.join(file), root.join(file)).unwrap();
    }
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["trial_id"] = Value::String(trial_id.to_string());
    trial["crucible_run_id"] = Value::String(run_id.to_string());
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["adapter_payload"]["trial_id"] = Value::String(trial_id.to_string());
    result["adapter_payload"]["crucible_run_id"] = Value::String(run_id.to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["trial_id"] = Value::String(trial_id.to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    root
}
#[test]
fn harbor_ingest_exposes_one_normal_row_and_rejects_duplicate_trial() {
    let source = fixture_root();
    let db = std::env::temp_dir().join(format!(
        "crucible-harness-census-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    let first = run_ingest(
        &source,
        &db,
        &source.join("trial.json"),
        &source.join("result.json"),
        Some(&source.join("grader.json")),
    );
    let provider = Command::new(source.join("fake-provider.sh"))
        .output()
        .expect("run fake provider");
    assert!(provider.status.success());
    assert!(String::from_utf8_lossy(&provider.stdout).contains("FAKE_PROVIDER_OK"));
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first_json["trial_status"], "success");

    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "census-run-001",
            "--json",
        ])
        .output()
        .expect("show census run");
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let detail: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(detail["run"]["runner_kind"], "harbor_task");
    assert_eq!(detail["harbor_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(detail["census_receipt"]["trial_id"], "census-trial-001");
    assert_eq!(
        detail["census_receipt"]["composition_requested"],
        "controlled_raw"
    );
    assert_eq!(detail["census_receipt"]["effort_requested"], "high");
    assert!(detail["census_receipt"]["agent_kwargs_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert!(detail["census_receipt"]["agent_allowed_hosts_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert_eq!(detail["exchange_references"].as_array().unwrap().len(), 1);
    let conn = Connection::open(&db).unwrap();
    let fields: (Option<String>, Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT composition_requested, effort_requested, agent_kwargs_digest, agent_allowed_hosts_digest FROM runner_exchange_records",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(fields.0.as_deref(), Some("controlled_raw"));
    assert_eq!(fields.1.as_deref(), Some("high"));
    assert_eq!(
        fields.2.as_deref(),
        detail["census_receipt"]["agent_kwargs_digest"].as_str()
    );
    assert_eq!(
        fields.3.as_deref(),
        detail["census_receipt"]["agent_allowed_hosts_digest"].as_str()
    );

    let duplicate = run_ingest(
        &source,
        &db,
        &source.join("trial.json"),
        &source.join("result.json"),
        Some(&source.join("grader.json")),
    );
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("duplicate census"));
    let _ = fs::remove_file(db);
}

#[test]
fn harbor_ingest_persists_canonical_kwargs_and_allowed_host_digests() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "identity",
        "trial.json",
        "census-trial-identity",
        "census-run-identity",
    );
    let request_path = root.join("request.json");
    let mut request: Value =
        serde_json::from_str(&fs::read_to_string(&request_path).unwrap()).unwrap();
    request["adapter_payload"]["agent_kwargs"] = serde_json::json!({
        "thinking": "high",
        "composition": "controlled_raw"
    });
    request["adapter_payload"]["agent_allowed_hosts"] =
        serde_json::json!(["mint.tail5f5eb4.ts.net"]);
    fs::write(&request_path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "census-run-identity",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let detail: Value = serde_json::from_slice(&show.stdout).unwrap();
    let kwargs = BTreeMap::from([
        ("composition".to_string(), "controlled_raw".to_string()),
        ("thinking".to_string(), "high".to_string()),
    ]);
    let mut hasher = sha2::Sha256::new();
    hasher.update(serde_json::to_vec(&kwargs).unwrap());
    let expected_kwargs = format!("sha256:{:x}", hasher.finalize());
    assert_eq!(
        detail["census_receipt"]["agent_kwargs_digest"],
        expected_kwargs
    );
    assert!(detail["census_receipt"]["agent_allowed_hosts_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_keeps_turn_fallback_and_scope_failures_reliable() {
    let source = fixture_root();
    for (name, trial_name, trial_id, run_id, code) in [
        (
            "turn13",
            "trial-turn-13.json",
            "census-trial-turn-13",
            "census-run-turn-13",
            "max_turns_exceeded",
        ),
        (
            "fallback",
            "trial-fallback.json",
            "census-trial-fallback",
            "census-run-fallback",
            "fallback_detected",
        ),
        (
            "scope",
            "trial-confinement.json",
            "census-trial-confinement",
            "census-run-confinement",
            "confinement_violation",
        ),
    ] {
        let root = variant_root(&source, name, trial_name, trial_id, run_id);
        let db = root.join("runs.sqlite");
        let output = run_ingest(
            &root,
            &db,
            &root.join("trial.json"),
            &root.join("result.json"),
            Some(&root.join("grader.json")),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["trial_status"], "reliability_failure");
        let conn = Connection::open(&db).unwrap();
        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM run_records), (SELECT count(*) FROM harbor_task_results), (SELECT count(*) FROM harness_census_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            counts,
            (0, 0, 1),
            "reliability must not enter score or task tables"
        );
        let stored: String = conn
            .query_row(
                "SELECT receipt_json FROM harness_census_receipts WHERE trial_id = ?1",
                [trial_id],
                |row| row.get(0),
            )
            .unwrap();
        let detail: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(detail["failure_code"], code);
        assert!(detail["hard_pass"].is_null());
        assert!(detail["task_points"].is_null());
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn harbor_ingest_rejects_exchange_identity_mismatch_before_persistence() {
    let source = fixture_root();
    let scratch = std::env::temp_dir().join(format!(
        "crucible-harness-census-mismatch-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).unwrap();
    let result_path = scratch.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(source.join("result.json")).unwrap()).unwrap();
    result["exchange_id"] = Value::String("different-exchange".to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let db = scratch.join("runs.sqlite");
    let output = run_ingest(
        &source,
        &db,
        &source.join("trial.json"),
        &result_path,
        Some(&source.join("grader.json")),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("result rejected"));
    assert!(!db.exists(), "identity mismatch must not create a ledger");
    let _ = fs::remove_dir_all(scratch);
}

#[test]
fn harbor_ingest_persists_provider_auth_failure_without_grader() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "provider-auth",
        "trial.json",
        "census-trial-provider-auth",
        "census-run-provider-auth",
    );
    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["status"] = Value::String("execution_error".to_string());
    result["output"] = Value::Null;
    result["provenance"]["response_model"] = Value::Null;
    result["error"] = serde_json::json!({
        "code": "provider_authentication_failed",
        "message": "provider authentication failed",
        "retryable": false,
        "detail": {}
    });
    result["adapter_payload"]["failure_class"] = Value::String("provider".to_string());
    result["adapter_payload"]["failure_stage"] = Value::String("launch".to_string());
    result["adapter_payload"]["failure_code"] =
        Value::String("provider_authentication_failed".to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let grader_path = root.join("grader.json");
    fs::remove_file(&grader_path).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(&root, &db, &root.join("trial.json"), &result_path, None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let conn = Connection::open(&db).unwrap();
    let counts: (i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM run_records), (SELECT count(*) FROM harbor_task_results), (SELECT count(*) FROM harness_census_receipts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        counts,
        (0, 0, 1),
        "provider reliability must not enter score tables"
    );
    let stored: String = conn
        .query_row(
            "SELECT receipt_json FROM harness_census_receipts WHERE trial_id = ?1",
            ["census-trial-provider-auth"],
            |row| row.get(0),
        )
        .unwrap();
    let receipt: Value = serde_json::from_str(&stored).unwrap();
    assert!(receipt["response_model_attestation"].is_null());
    assert_eq!(receipt["trial_status"], "reliability_failure");
    assert_eq!(receipt["failure_class"], "provider");
    assert_eq!(receipt["failure_stage"], "launch");
    assert_eq!(receipt["failure_code"], "provider_authentication_failed");
    for field in [
        "hard_pass",
        "task_points",
        "grader_cost_usd",
        "grader_ms",
        "grader_receipt_ref",
    ] {
        assert!(receipt[field].is_null(), "{field} must be null");
    }
    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["runs", "show", "census-run-provider-auth", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .expect("show receipt-only reliability run");
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show["run"]["n"], 0);
    assert!(show["run"]["point"].is_null());
    assert_eq!(show["run"]["trusted"], false);
    assert!(show
        .get("harbor_tasks")
        .map(|tasks| tasks.as_array().is_some_and(Vec::is_empty))
        .unwrap_or(true));
    assert_eq!(
        show["census_receipt"]["failure_code"],
        "provider_authentication_failed"
    );

    let history = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["runs", "history", "--db"])
        .arg(&db)
        .args([
            "--benchmark",
            "harness-census-v0",
            "--config",
            "reliability:census-trial-provider-auth",
            "--json",
        ])
        .output()
        .expect("query score history after reliability failure");
    assert!(
        history.status.success(),
        "{}",
        String::from_utf8_lossy(&history.stderr)
    );
    let history: Value = serde_json::from_slice(&history.stdout).unwrap();
    assert!(
        history["points"].as_array().unwrap().is_empty(),
        "reliability receipts must not enter score history"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_rejects_missing_grader_for_success() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "missing-grader-success",
        "trial.json",
        "census-trial-missing-grader",
        "census-run-missing-grader",
    );
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        None,
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a grader receipt"));
    assert!(!db.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_rejects_present_grader_identity_mismatch() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "grader-identity",
        "trial.json",
        "census-trial-grader-identity",
        "census-run-grader-identity",
    );
    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["campaign_id"] = Value::String("different-campaign".to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("grader receipt campaign_id"));
    assert!(!db.exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_rejects_malformed_failure_fields() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "malformed-failure",
        "trial.json",
        "census-trial-malformed-failure",
        "census-run-malformed-failure",
    );
    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["adapter_payload"]["failure_class"] = Value::String("not-canonical".to_string());
    result["adapter_payload"]["failure_stage"] = Value::String("launch".to_string());
    result["adapter_payload"]["failure_code"] = Value::String("adapter_timeout".to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(&root, &db, &root.join("trial.json"), &result_path, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("unsupported Harbor exchange failure_class"));
    assert!(!db.exists());
    result["adapter_payload"]["failure_class"] = Value::String("provider".to_string());
    result["adapter_payload"]["failure_code"] = Value::String("Provider-Code".to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let output = run_ingest(&root, &db, &root.join("trial.json"), &result_path, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("failure_code must be a lower_snake_case token"));

    let payload = result["adapter_payload"].as_object_mut().unwrap();
    for key in ["failure_class", "failure_stage", "failure_code"] {
        payload.remove(key);
    }
    result["status"] = Value::String("execution_error".to_string());
    result["output"] = Value::Null;
    result["error"] = serde_json::json!({
        "code": "Provider-Code",
        "message": "provider request failed",
        "retryable": false,
        "detail": {}
    });
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let output = run_ingest(&root, &db, &root.join("trial.json"), &result_path, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("Harbor exchange error code must be a lower_snake_case token"));
    let _ = fs::remove_dir_all(root);
}
#[test]
fn harbor_ingest_rejects_typed_grader_schema_and_numbers() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "typed-grader",
        "trial.json",
        "census-trial-typed-grader",
        "census-run-typed-grader",
    );
    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["schema_version"] = Value::String("wrong.schema.v1".to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("grader receipt schema"));
    grader["schema_version"] = Value::String("harness_census.grader_receipt.v1".to_string());
    grader["task_points"] = Value::String("1.0".to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("parsing JSON"));
    grader["task_points"] = serde_json::json!(1.0);
    grader["grader_identity"] = Value::String("other_grader".to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();

    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("grader_identity"));
    grader["grader_identity"] = Value::String("harness_census_deterministic".to_string());
    grader["grader_digest"] = Value::String("not-a-digest".to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("grader_digest"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_persists_valid_quality_failure() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "quality-failure",
        "trial.json",
        "census-trial-quality-failure",
        "census-run-quality-failure",
    );
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["verifier_result"]["rewards"]["reward"] = serde_json::json!(0.5);
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    fs::copy(
        source.join("grader-quality-failure.json"),
        root.join("grader.json"),
    )
    .unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &trial_path,
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["trial_status"], "quality_failure");
    let conn = Connection::open(&db).unwrap();
    let counts: (i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM run_records), (SELECT count(*) FROM harbor_task_results)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1));
    let _ = fs::remove_dir_all(root);
}
#[test]
fn harbor_ingest_keeps_missing_controlled_effort_reliable() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "missing-effort-attestation",
        "trial.json",
        "census-trial-missing-effort",
        "census-run-missing-effort",
    );
    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["adapter_payload"]
        .as_object_mut()
        .unwrap()
        .remove("response_effort_attestation");
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &result_path,
        Some(&root.join("grader.json")),
    );
    assert!(output.status.success());
    let conn = Connection::open(&db).unwrap();
    let stored: String = conn
        .query_row(
            "SELECT receipt_json FROM harness_census_receipts WHERE trial_id = ?1",
            ["census-trial-missing-effort"],
            |row| row.get(0),
        )
        .unwrap();
    let receipt: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(receipt["trial_status"], "reliability_failure");
    assert!(receipt["response_effort_attestation"].is_null());
    assert!(receipt["task_points"].is_null());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_rejects_contradictory_trial_and_exchange_identity() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "contradictory-identity",
        "trial.json",
        "census-trial-contradictory",
        "census-run-contradictory",
    );
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["source_cluster"] = Value::String("other-cluster".to_string());
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &trial_path,
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("source_cluster"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_migrates_legacy_response_model_without_losing_rows_or_indexes() {
    let db = std::env::temp_dir().join(format!(
        "crucible-harness-census-response-model-migration-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE invocations (
                 invocation_id TEXT PRIMARY KEY,
                 created_at_unix_ms INTEGER NOT NULL,
                 output_dir TEXT NOT NULL,
                 run_report_path TEXT NOT NULL,
                 report_schema_version TEXT NOT NULL,
                 report_json TEXT NOT NULL
             );
             INSERT INTO invocations VALUES (
                 'legacy-invocation', 1, 'out', 'out/report.json', 'v1', '{}'
             );
             CREATE TABLE run_records (
                 run_id TEXT PRIMARY KEY,
                 invocation_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL,
                 benchmark_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 runner_kind TEXT NOT NULL,
                 config_id TEXT NOT NULL,
                 provider TEXT,
                 model TEXT,
                 created_at_unix_ms INTEGER NOT NULL,
                 output_dir TEXT NOT NULL,
                 run_report_path TEXT NOT NULL,
                 evidence_path TEXT,
                 spec_path TEXT,
                 score_metric TEXT NOT NULL,
                 successes INTEGER NOT NULL,
                 n INTEGER NOT NULL,
                 point REAL,
                 lower REAL NOT NULL,
                 upper REAL NOT NULL,
                 confidence REAL NOT NULL,
                 score_method TEXT NOT NULL,
                 eval_json TEXT NOT NULL,
                 response_model TEXT NOT NULL
             );
             CREATE INDEX idx_legacy_run_records_benchmark
                 ON run_records(benchmark_id, created_at_unix_ms DESC);
             INSERT INTO run_records VALUES (
                 'legacy-run', 'legacy-invocation', 0, 'legacy-benchmark',
                 'Legacy', 'harbor_task', 'legacy-config', 'provider', 'requested',
                 1, 'out', 'out/report.json', NULL, NULL, 'hard_pass', 1, 1,
                 1.0, 0.5, 1.0, 0.95, 'wilson', '{}', 'provider/legacy'
             );",
        )
        .unwrap();
    }
    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "legacy-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let detail: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(detail["run"]["run_id"], "legacy-run");
    assert_eq!(detail["run"]["response_model"], "provider/legacy");
    let conn = Connection::open(&db).unwrap();
    let not_null: i64 = conn
        .query_row(
            "SELECT \"notnull\" FROM pragma_table_info('run_records') WHERE name = 'response_model'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(not_null, 0);
    let index_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_legacy_run_records_benchmark'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 1);
    let _ = fs::remove_file(db);
}
