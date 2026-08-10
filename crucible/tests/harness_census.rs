use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};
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
    run_ingest_with_args(root, db, trial, result, grader, &[])
}

fn run_ingest_with_transcript_ref(
    root: &Path,
    db: &Path,
    trial: &Path,
    result: &Path,
    grader: Option<&Path>,
    transcript_ref: &str,
) -> std::process::Output {
    run_ingest_with_args(
        root,
        db,
        trial,
        result,
        grader,
        &["--transcript-ref", transcript_ref],
    )
}

fn run_ingest_with_args(
    root: &Path,
    db: &Path,
    trial: &Path,
    result: &Path,
    grader: Option<&Path>,
    extra_args: &[&str],
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crucible"));
    command
        .args(["runner-exchange", "ingest-harbor"])
        .args(["--root", root.to_str().unwrap()])
        .args(["--request", root.join("request.json").to_str().unwrap()])
        .args(["--result", result.to_str().unwrap()])
        .args(["--trial", trial.to_str().unwrap()])
        .args(["--db", db.to_str().unwrap(), "--json"])
        .args(extra_args);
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
    fs::copy(
        source.join("stage-manifest.json"),
        root.join("stage-manifest.json"),
    )
    .unwrap();
    for file in ["evidence/final-state.txt", "evidence/transcript.jsonl"] {
        fs::copy(source.join(file), root.join(file)).unwrap();
    }
    let request: Value =
        serde_json::from_str(&fs::read_to_string(root.join("request.json")).unwrap()).unwrap();
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["trial_id"] = Value::String(trial_id.to_string());
    trial["crucible_run_id"] = Value::String(run_id.to_string());
    trial["task_id"] = request["task_id"].clone();
    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["adapter_payload"]["trial_id"] = Value::String(trial_id.to_string());
    result["adapter_payload"]["crucible_run_id"] = Value::String(run_id.to_string());
    for field in ["row_id", "cohort_id", "baseline_id"] {
        if let Some(value) = result["adapter_payload"]
            .get(field)
            .filter(|value| !value.is_null())
        {
            trial[field] = value.clone();
        } else {
            trial.as_object_mut().unwrap().remove(field);
        }
    }
    for field in [
        "dockerfile_digest",
        "gateway_digest",
        "gateway_dockerfile_digest",
        "compose_digest",
    ] {
        trial[field] = result["adapter_payload"][field].clone();
    }
    trial["stage_manifest_digest"] = result["adapter_payload"]["stage_manifest_digest"].clone();
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["trial_id"] = Value::String(trial_id.to_string());
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    root
}
fn digest(ch: char) -> String {
    format!("sha256:{}", std::iter::repeat_n(ch, 64).collect::<String>())
}
fn json_digest<T: Serialize>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap();
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    format!("sha256:{:x}", hasher.finalize())
}
fn task_set_digest(tasks: &[(String, String)]) -> String {
    let mut sorted = tasks.to_vec();
    sorted.sort();
    let normalized = sorted
        .into_iter()
        .map(|(task, comparison)| {
            (
                task,
                comparison
                    .strip_prefix("sha256:")
                    .unwrap_or(&comparison)
                    .to_string(),
            )
        })
        .collect::<Vec<_>>();
    json_digest(&normalized)
}

fn cell_task_root(
    source: &Path,
    name: &str,
    cell_id: &str,
    composition: &str,
    task_identity: (&str, &str, &str),
    cell_identity: (&str, &str, &str, &str),
) -> PathBuf {
    let (task_id, task_digest, comparison_task_digest) = task_identity;
    let (set_digest, cluster, context_digest, stage_manifest_digest) = cell_identity;
    let run_id = format!("{cell_id}--{task_id}");
    let trial_id = format!("trial-{cell_id}-{task_id}");
    let root = variant_root(source, name, "trial.json", &trial_id, &run_id);
    let request_path = root.join("request.json");
    let mut request: Value =
        serde_json::from_str(&fs::read_to_string(&request_path).unwrap()).unwrap();
    request["task_id"] = Value::String(task_id.to_string());
    request["exchange_id"] = Value::String(format!("exchange-{cell_id}-{task_id}"));
    request["provenance"]["invocation_id"] =
        Value::String(format!("invocation-{cell_id}-{task_id}"));
    fs::write(&request_path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();

    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["exchange_id"] = Value::String(format!("exchange-{cell_id}-{task_id}"));
    let candidate = result["candidate"].clone();
    let adapter_digest = result["adapter"]["digest"].clone();
    let payload = result["adapter_payload"].as_object_mut().unwrap();
    payload.insert("cell_id".to_string(), Value::String(cell_id.to_string()));
    payload.insert(
        "cell_run_id".to_string(),
        Value::String(format!("harness-census-v0--{cell_id}")),
    );
    payload.insert(
        "task_set_digest".to_string(),
        Value::String(set_digest.to_string()),
    );
    payload.insert("task_set_size".to_string(), Value::Number(3.into()));
    payload.insert(
        "task_digest".to_string(),
        Value::String(task_digest.to_string()),
    );
    payload.insert(
        "comparison_task_digest".to_string(),
        Value::String(comparison_task_digest.to_string()),
    );
    payload.insert("dockerfile_digest".to_string(), Value::String(digest('d')));
    payload.insert("gateway_digest".to_string(), Value::String(digest('e')));
    payload.insert(
        "gateway_dockerfile_digest".to_string(),
        Value::String(digest('f')),
    );
    payload.insert("compose_digest".to_string(), Value::String(digest('0')));
    payload.insert(
        "source_cluster".to_string(),
        Value::String(cluster.to_string()),
    );
    payload.insert(
        "context_digest".to_string(),
        Value::String(context_digest.to_string()),
    );
    payload.insert(
        "context_manifest_digest".to_string(),
        Value::String(digest('6')),
    );
    payload.insert(
        "context_pack_digest".to_string(),
        Value::String(digest('7')),
    );
    payload.insert(
        "stage_manifest_digest".to_string(),
        Value::String(stage_manifest_digest.to_string()),
    );
    payload.insert(
        "composition".to_string(),
        Value::String(composition.to_string()),
    );
    payload.insert(
        "row_id".to_string(),
        Value::String(json_digest(&[
            "harness-census-v0",
            "openrouter/deepseek/deepseek-v4-flash-0731",
            "high",
            "omp",
            composition,
        ])),
    );
    payload.insert(
        "cohort_id".to_string(),
        Value::String(json_digest(&[
            "harness-census-v0",
            "openrouter/deepseek/deepseek-v4-flash-0731",
            "high",
            "openrouter/deepseek/deepseek-v4-flash-0731",
            "high",
        ])),
    );
    payload.insert(
        "composition_digest".to_string(),
        Value::String(digest(if composition.ends_with("enriched") {
            'e'
        } else {
            'd'
        })),
    );
    payload.get_mut("agent_kwargs").unwrap()["composition"] =
        Value::String(composition.to_string());
    let model = format!(
        "{}/{}",
        candidate["model"]["provider"].as_str().unwrap(),
        candidate["model"]["name"].as_str().unwrap()
    );
    let staged_tasks = |stage_cell_id: &str| {
        let task_specs = if task_id.starts_with("task-") {
            let execution_digests = if stage_cell_id == "enriched" {
                [digest('4'), digest('5'), digest('6')]
            } else {
                [digest('1'), digest('2'), digest('3')]
            };
            vec![
                ("task-a", execution_digests[0].clone(), digest('a')),
                ("task-b", execution_digests[1].clone(), digest('b')),
                ("task-c", execution_digests[2].clone(), digest('c')),
            ]
        } else if task_id.starts_with("quality-") || task_id == "reliability" {
            vec![
                ("quality-a", digest('1'), digest('a')),
                ("quality-b", digest('2'), digest('b')),
                ("reliability", digest('3'), digest('c')),
            ]
        } else {
            vec![
                (
                    task_id,
                    task_digest.to_string(),
                    comparison_task_digest.to_string(),
                ),
                ("placeholder-b", digest('b'), digest('b')),
                ("placeholder-c", digest('c'), digest('c')),
            ]
        };
        task_specs
            .into_iter()
            .map(|(id, task, comparison)| json!({"task_id": id, "task_digest": task, "comparison_task_digest": comparison, "dockerfile_digest": payload["dockerfile_digest"], "gateway_digest": payload["gateway_digest"], "gateway_dockerfile_digest": payload["gateway_dockerfile_digest"], "compose_digest": payload["compose_digest"], "source_cluster": cluster, "context_manifest_digest": payload["context_manifest_digest"], "context_pack_digest": payload["context_pack_digest"], "context_digest": payload["context_digest"], "skill_digest": payload["skill_digest"], "grader_digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}))
            .collect::<Vec<_>>()
    };
    let stage_summary = |stage_cell_id: &str, stage_composition: &str| {
        let stage_kwargs = json!({"composition": stage_composition, "thinking": "high"});
        let stage_composition_digest = digest(if stage_composition.ends_with("enriched") {
            'e'
        } else {
            'd'
        });
        json!({
            "cell_id": stage_cell_id, "cell_run_id": format!("harness-census-v0--{stage_cell_id}"), "cell_kind": "controlled",
            "harness": "omp", "harness_version": "17.2.11", "composition": stage_composition,
            "model_requested": model, "effort_requested": candidate["reasoning_effort"],
            "provider_route_resolved": payload["provider_route_resolved"], "provider_effort_resolved": payload["provider_effort_resolved"],
            "default_resolution_source": Value::Null, "effort_source": payload["effort_source"],
            "row_id": json_digest(&["harness-census-v0", "openrouter/deepseek/deepseek-v4-flash-0731", "high", "omp", stage_composition]),
            "cohort_id": payload["cohort_id"], "baseline_id": Value::Null,
            "profile_digest": payload["profile_digest"], "task_set_digest": payload["task_set_digest"], "task_set_size": 3,
            "retry_policy_digest": payload["retry_policy_digest"], "agent_kwargs_base_digest": json_digest(&json!({})),
            "agent_kwargs_digest": json_digest(&stage_kwargs), "agent_allowed_hosts_digest": json_digest(&payload["agent_allowed_hosts"]),
            "composition_digest": stage_composition_digest, "adapter_digest": adapter_digest, "mcp_digest": payload["mcp_digest"], "tool_manifest_digest": payload["tool_manifest_digest"],
            "dockerfile_digest": payload["dockerfile_digest"], "gateway_digest": payload["gateway_digest"], "gateway_dockerfile_digest": payload["gateway_dockerfile_digest"], "compose_digest": payload["compose_digest"],
            "network_mode": payload["network_mode"], "transport_network_mode": payload["transport_network_mode"], "network_enforcement": payload["network_enforcement"], "task_network_enforcement": payload["task_network_enforcement"]
        })
    };
    let mut stage_cells = serde_json::Map::new();
    if matches!(cell_id, "raw" | "enriched") {
        for (stage_cell_id, stage_composition) in [
            ("raw", "controlled_raw"),
            ("enriched", "controlled_enriched"),
        ] {
            stage_cells.insert(
                stage_cell_id.to_string(),
                json!({"summary": stage_summary(stage_cell_id, stage_composition), "tasks": staged_tasks(stage_cell_id)}),
            );
        }
    } else {
        stage_cells.insert(
            cell_id.to_string(),
            json!({"summary": stage_summary(cell_id, composition), "tasks": staged_tasks(cell_id)}),
        );
    }
    let stage = json!({"schema_version": "harness_census.stage_manifest.v1", "campaign_id": "harness-census-v0", "cells": stage_cells});
    let actual_stage_digest = json_digest(&stage);
    fs::write(
        root.join("stage-manifest.json"),
        serde_json::to_vec_pretty(&stage).unwrap(),
    )
    .unwrap();
    let bound_stage_digest = if stage_manifest_digest == digest('a') {
        stage_manifest_digest.to_string()
    } else {
        actual_stage_digest
    };
    payload.insert(
        "stage_manifest_digest".to_string(),
        Value::String(bound_stage_digest.clone()),
    );
    let payload_identity = payload.clone();
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();

    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["task_name"] = Value::String(task_id.to_string());
    trial["task_id"] = Value::String(task_id.to_string());
    trial["source_cluster"] = Value::String(cluster.to_string());
    trial["stage_manifest_digest"] = Value::String(bound_stage_digest);
    trial["cell_id"] = Value::String(cell_id.to_string());
    trial["cell_run_id"] = Value::String(format!("harness-census-v0--{cell_id}"));
    trial["task_set_digest"] = Value::String(set_digest.to_string());
    trial["task_set_size"] = Value::Number(3.into());
    trial["task_digest"] = Value::String(task_digest.to_string());
    trial["comparison_task_digest"] = Value::String(comparison_task_digest.to_string());
    for field in [
        "row_id",
        "cohort_id",
        "baseline_id",
        "dockerfile_digest",
        "gateway_digest",
        "gateway_dockerfile_digest",
        "compose_digest",
        "context_manifest_digest",
        "context_pack_digest",
        "network_mode",
        "transport_network_mode",
        "network_enforcement",
        "task_network_enforcement",
    ] {
        if let Some(value) = payload_identity.get(field).filter(|value| !value.is_null()) {
            trial[field] = value.clone();
        } else {
            trial.as_object_mut().unwrap().remove(field);
        }
    }
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();

    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["trial_id"] = Value::String(trial_id);
    grader["task_id"] = Value::String(task_id.to_string());
    for field in ["row_id", "cohort_id", "baseline_id"] {
        if let Some(value) = payload_identity.get(field).filter(|value| !value.is_null()) {
            grader[field] = value.clone();
        } else {
            grader.as_object_mut().unwrap().remove(field);
        }
    }
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    root
}
fn reliability_cell_task_root(
    source: &Path,
    name: &str,
    cell_id: &str,
    composition: &str,
    task_identity: (&str, &str, &str),
    cell_identity: (&str, &str, &str, &str),
) -> PathBuf {
    let (task_id, task_digest, comparison_task_digest) = task_identity;
    let (set_digest, cluster, _context_digest, _stage_manifest_digest) = cell_identity;
    let root = cell_task_root(
        source,
        name,
        cell_id,
        composition,
        task_identity,
        cell_identity,
    );
    let trial_path = root.join("trial.json");
    fs::copy(source.join("trial-fallback.json"), &trial_path).unwrap();
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["trial_id"] = Value::String(format!("trial-{cell_id}-{task_id}"));
    trial["crucible_run_id"] = Value::String(format!("{cell_id}--{task_id}"));
    trial["task_name"] = Value::String(task_id.to_string());
    trial["source_cluster"] = Value::String(cluster.to_string());
    let result: Value =
        serde_json::from_str(&fs::read_to_string(root.join("result.json")).unwrap()).unwrap();
    trial["stage_manifest_digest"] = result["adapter_payload"]["stage_manifest_digest"].clone();
    trial["cell_id"] = Value::String(cell_id.to_string());
    trial["cell_run_id"] = Value::String(format!("harness-census-v0--{cell_id}"));
    trial["task_set_digest"] = Value::String(set_digest.to_string());
    trial["task_set_size"] = Value::Number(3.into());
    trial["task_digest"] = Value::String(task_digest.to_string());
    trial["comparison_task_digest"] = Value::String(comparison_task_digest.to_string());
    trial["task_id"] = Value::String(task_id.to_string());
    for field in [
        "row_id",
        "cohort_id",
        "baseline_id",
        "dockerfile_digest",
        "gateway_digest",
        "gateway_dockerfile_digest",
        "compose_digest",
        "context_manifest_digest",
        "context_pack_digest",
        "network_mode",
        "transport_network_mode",
        "network_enforcement",
        "task_network_enforcement",
    ] {
        if let Some(value) = result["adapter_payload"]
            .get(field)
            .filter(|value| !value.is_null())
        {
            trial[field] = value.clone();
        } else {
            trial.as_object_mut().unwrap().remove(field);
        }
    }
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    root
}
#[test]
fn harbor_ingest_exposes_one_normal_row_and_reuses_exact_replay() {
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
            "harness-census-v0--cell-001",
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
    let receipt = &detail["census_receipts"][0];
    assert_eq!(receipt["trial_id"], "census-trial-001");
    assert_eq!(receipt["composition_requested"], "controlled_raw");
    assert_eq!(receipt["effort_requested"], "high");
    assert!(receipt["agent_kwargs_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert!(receipt["agent_allowed_hosts_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    assert_eq!(detail["exchange_references"].as_array().unwrap().len(), 1);
    let conn = Connection::open(&db).unwrap();
    let fields: (Option<String>, Option<i64>, Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT e.comparison_task_digest, e.task_set_size,
                    c.comparison_task_digest, c.task_set_size
             FROM runner_exchange_records e
             JOIN harness_census_receipts c ON c.exchange_record_id = e.record_id",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(fields.0, fields.2);
    assert_eq!(fields.1, fields.3);
    assert_eq!(
        fields.0.as_deref(),
        receipt["comparison_task_digest"].as_str()
    );
    assert_eq!(fields.1, receipt["task_set_size"].as_i64());

    let replay = run_ingest(
        &source,
        &db,
        &source.join("trial.json"),
        &source.join("result.json"),
        Some(&source.join("grader.json")),
    );
    assert!(replay.status.success());
    let replay_json: Value = serde_json::from_slice(&replay.stdout).unwrap();
    assert_eq!(replay_json["attempt_reused"], true);
    let normalized: (i64, String, String, i64) = conn
        .query_row(
            "SELECT COUNT(*), status, outcome, quality_eligible FROM eval_attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(normalized, (1, "completed".into(), "pass".into(), 1));
    let cas_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM eval_attempt_artifacts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(cas_count, 6);
    let _ = fs::remove_file(db);
}

#[test]
fn harbor_projection_refs_survive_source_tree_deletion() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "cas-source-deletion",
        "trial.json",
        "census-trial-cas",
        "census-run-cas",
    );
    let request_path = root.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&request_path).unwrap()).unwrap();
    request["trust"]["required_evidence_kinds"] = serde_json::json!(["final_state"]);
    request["trust"]["require_transcript"] = Value::Bool(false);
    fs::write(&request_path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
    let db_root = std::env::temp_dir().join(format!(
        "crucible-harness-census-cas-db-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&db_root);
    fs::create_dir_all(&db_root).unwrap();
    let db = db_root.join("runs.sqlite");
    let result_path = root.join("result.json");
    let mut result: Value = serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
    let transcript = result["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["kind"] == "transcript")
        .cloned()
        .unwrap();
    let transcript_ref = format!(
        "sha256:{}@{}",
        transcript["sha256"].as_str().unwrap(),
        transcript["path"].as_str().unwrap()
    );
    result["evidence"] = Value::Array(
        result["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|evidence| evidence["kind"] != "transcript")
            .cloned()
            .collect(),
    );
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
    let first = run_ingest_with_transcript_ref(
        &root,
        &db,
        &root.join("trial.json"),
        &result_path,
        Some(&root.join("grader.json")),
        &transcript_ref,
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert!(first_json["transcript_ref"]
        .as_str()
        .unwrap()
        .starts_with("cas://sha256/"));
    fn push_cas_uri(projected_uris: &mut Vec<String>, value: &Value) {
        if let Some(uri) = value.as_str() {
            if uri.starts_with("cas://sha256/") && !projected_uris.iter().any(|item| item == uri) {
                projected_uris.push(uri.to_string());
            }
        }
    }
    let mut projected_uris = Vec::new();
    for field in [
        "request_ref",
        "result_ref",
        "failure_detail_ref",
        "grader_receipt_ref",
        "transcript_ref",
    ] {
        push_cas_uri(&mut projected_uris, &first_json[field]);
    }
    if let Some(values) = first_json["evidence_refs"].as_array() {
        for value in values {
            push_cas_uri(&mut projected_uris, value);
        }
    }
    if let Some(values) = first_json["attempt_artifacts"].as_array() {
        for value in values {
            push_cas_uri(&mut projected_uris, &value["cas_uri"]);
        }
    }

    fs::remove_dir_all(&root).unwrap();
    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "harness-census-v0--cell-001",
            "--json",
        ])
        .output()
        .expect("show census projection after source deletion");
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let detail: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert!(detail["run"]["run_report"]
        .as_str()
        .unwrap()
        .starts_with("cas://sha256/"));
    assert!(detail["run"]["evidence_path"]
        .as_str()
        .unwrap()
        .starts_with("cas://sha256/"));
    let receipt = &detail["census_receipts"][0];
    assert!(receipt["runner_exchange_request_ref"]
        .as_str()
        .unwrap()
        .contains('@'));
    assert!(receipt["runner_exchange_result_ref"]
        .as_str()
        .unwrap()
        .contains('@'));
    for exchange in detail["exchange_references"].as_array().unwrap() {
        push_cas_uri(&mut projected_uris, &exchange["request_ref"]);
        push_cas_uri(&mut projected_uris, &exchange["result_ref"]);
    }
    for task in detail["harbor_tasks"].as_array().unwrap() {
        for artifact in task["artifacts"].as_array().unwrap() {
            push_cas_uri(&mut projected_uris, artifact);
        }
    }
    assert!(
        projected_uris.len() >= 6,
        "all direct Harbor artifacts must project to CAS"
    );
    let list = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["runs", "list", "--db", db.to_str().unwrap(), "--json"])
        .output()
        .expect("list census projection after source deletion");
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["runs"].as_array().unwrap().len(), 1);

    for uri in projected_uris {
        let resolved = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args([
                "ledger",
                "artifact",
                "--db",
                db.to_str().unwrap(),
                &uri,
                "--json",
            ])
            .output()
            .expect("resolve projected CAS URI");
        assert!(
            resolved.status.success(),
            "{}",
            String::from_utf8_lossy(&resolved.stderr)
        );
        let resolved_json: Value = serde_json::from_slice(&resolved.stdout).unwrap();
        assert_eq!(resolved_json["uri"], uri);
        assert!(Path::new(resolved_json["path"].as_str().unwrap()).is_file());
    }
    let _ = fs::remove_dir_all(db_root);
}

#[test]
fn harbor_exact_replay_survives_deleted_non_input_sources() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "cas-replay-deleted-sources",
        "trial.json",
        "census-trial-replay-cas",
        "census-run-replay-cas",
    );
    let db = std::env::temp_dir().join(format!(
        "crucible-harness-census-replay-cas-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    let first = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    fs::remove_dir_all(root.join("evidence")).unwrap();
    fs::remove_file(root.join("stage-manifest.json")).unwrap();
    let replay = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay_json: Value = serde_json::from_slice(&replay.stdout).unwrap();
    assert_eq!(replay_json["attempt_reused"], true);
    let conn = Connection::open(&db).unwrap();
    let counts: (i64, i64, i64) = conn
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM eval_attempts),
                (SELECT COUNT(*) FROM harness_census_receipts),
                (SELECT COUNT(*) FROM runner_exchange_records)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1, 1));
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_file(db);
}

#[test]
fn harbor_projection_abort_leaves_registration_retryable_until_replay() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "projection-abort-retry",
        "trial.json",
        "census-trial-abort",
        "census-run-abort",
    );
    let db = root.join("runs.sqlite");
    let init = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args(["ledger", "list", "--db", db.to_str().unwrap(), "--json"])
        .output()
        .expect("initialize Harbor rollback ledger");
    assert!(init.status.success());
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER abort_harbor_projection
         BEFORE INSERT ON harness_census_receipts
         BEGIN
             SELECT RAISE(ABORT, 'abort Harbor projection');
         END;",
    )
    .unwrap();
    drop(conn);

    let aborted = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(!aborted.status.success());
    assert!(
        aborted.stdout.is_empty(),
        "failed ingest must emit no success JSON"
    );
    let conn = Connection::open(&db).unwrap();
    let state: (String, i64, i64) = conn
        .query_row(
            "SELECT
                (SELECT status FROM eval_attempts LIMIT 1),
                (SELECT COUNT(*) FROM harness_census_receipts),
                (SELECT COUNT(*) FROM runner_exchange_records)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, ("registered".to_string(), 0, 0));
    conn.execute("DROP TRIGGER abort_harbor_projection", [])
        .unwrap();
    drop(conn);

    let replay = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let conn = Connection::open(&db).unwrap();
    let state: (String, i64, i64) = conn
        .query_row(
            "SELECT
                (SELECT status FROM eval_attempts LIMIT 1),
                (SELECT COUNT(*) FROM harness_census_receipts),
                (SELECT COUNT(*) FROM runner_exchange_records)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, ("completed".to_string(), 1, 1));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_rejects_conflicting_replay_content() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "conflicting-replay",
        "trial.json",
        "census-trial-conflict",
        "census-run-conflict",
    );
    let db = root.join("runs.sqlite");
    let first = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let exact_replay = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(exact_replay.status.success());
    let exact_json: Value = serde_json::from_slice(&exact_replay.stdout).unwrap();
    assert_eq!(exact_json["attempt_reused"], true);

    let request_path = root.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&request_path).unwrap()).unwrap();
    request["adapter_payload"]["replay_variant"] = json!("request-changed");
    fs::write(&request_path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
    let request_replay = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(!request_replay.status.success());
    assert!(String::from_utf8_lossy(&request_replay.stderr)
        .contains("conflicts with an existing identity"));

    fs::copy(source.join("request.json"), &request_path).unwrap();
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_slice(&fs::read(&trial_path).unwrap()).unwrap();
    trial["assistant_turns"] = json!(11);
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
    let trial_replay = run_ingest(
        &root,
        &db,
        &trial_path,
        &root.join("result.json"),
        Some(&root.join("grader.json")),
    );
    assert!(!trial_replay.status.success());
    assert!(String::from_utf8_lossy(&trial_replay.stderr)
        .contains("conflicts with an existing identity"));

    let conn = Connection::open(&db).unwrap();
    let normalized: (i64, String, String, i64) = conn
        .query_row(
            "SELECT COUNT(*), status, outcome, quality_eligible FROM eval_attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(normalized, (1, "completed".into(), "pass".into(), 1));
    let _ = fs::remove_dir_all(root);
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
    request["adapter_payload"]["agent_allowed_hosts"] = serde_json::json!(["mint-gateway"]);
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
    let receipt = &detail["census_receipts"][0];
    let kwargs = BTreeMap::from([
        ("composition".to_string(), "controlled_raw".to_string()),
        ("thinking".to_string(), "high".to_string()),
    ]);
    let mut hasher = sha2::Sha256::new();
    hasher.update(serde_json::to_vec(&kwargs).unwrap());
    let expected_kwargs = format!("sha256:{:x}", hasher.finalize());
    assert_eq!(receipt["agent_kwargs_digest"], expected_kwargs);
    assert!(receipt["agent_allowed_hosts_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn harbor_ingest_keeps_turn_fallback_and_scope_failures_reliable() {
    let source = fixture_root();
    for (name, trial_name, trial_id, run_id, code, status) in [
        (
            "turn13",
            "trial-turn-13.json",
            "census-trial-turn-13",
            "census-run-turn-13",
            "max_turns_exceeded",
            "failed",
        ),
        (
            "fallback",
            "trial-fallback.json",
            "census-trial-fallback",
            "census-run-fallback",
            "fallback_detected",
            "invalid",
        ),
        (
            "scope",
            "trial-confinement.json",
            "census-trial-confinement",
            "census-run-confinement",
            "confinement_violation",
            "invalid",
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
        assert_eq!(counts, (1, 1, 1));
        let run: (i64, String, i64) = conn
            .query_row(
                "SELECT n, cell_status, trusted FROM run_records",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(run, (0, "invalid".into(), 0));
        let task: (i64, Option<String>) = conn
            .query_row(
                "SELECT quality_eligible, reliability_failure_json FROM harbor_task_results",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(task.0, 0);
        assert!(task.1.is_some());
        let normalized: (i64, String, String, i64) = conn
            .query_row(
                "SELECT COUNT(*), status, outcome, quality_eligible FROM eval_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(normalized, (1, status.into(), "unknown".into(), 0));
        let cas_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM eval_attempt_artifacts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(cas_count, 6);
        let list = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args([
                "ledger",
                "list",
                "--db",
                db.to_str().unwrap(),
                "--source",
                "direct_harbor",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(list.status.success());
        let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
        assert_eq!(list_json["attempts"].as_array().unwrap().len(), 1);
        let attempt_id = list_json["attempts"][0]["attempt_id"].as_str().unwrap();
        let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args([
                "ledger",
                "show",
                "--db",
                db.to_str().unwrap(),
                attempt_id,
                "--json",
            ])
            .output()
            .unwrap();
        assert!(show.status.success());
        let show_json: Value = serde_json::from_slice(&show.stdout).unwrap();
        assert_eq!(show_json["artifacts"].as_array().unwrap().len(), 6);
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
fn harbor_ingest_persists_native_provider_auth_failure_without_grader() {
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
    let mint_host = "mint-gateway";
    let request_path = root.join("request.json");
    let mut request: Value =
        serde_json::from_str(&fs::read_to_string(&request_path).unwrap()).unwrap();
    request["candidate"]["model"] = Value::Null;
    request["candidate"]["reasoning_effort"] = Value::Null;
    request["authority"]["network"] = Value::String("allowlist".to_string());
    request["authority"]["allowed_hosts"] = serde_json::json!([mint_host]);
    request["trust"]["require_response_model"] = Value::Bool(false);
    result["candidate"]["model"] = Value::Null;
    result["candidate"]["reasoning_effort"] = Value::Null;
    result["adapter_payload"]["cell_kind"] = Value::String("native_default".to_string());
    result["adapter_payload"]["composition"] = Value::String("native_default".to_string());
    result["adapter_payload"]["network_mode"] = Value::String("public".to_string());
    result["adapter_payload"]["transport_network_mode"] = Value::String("allowlist".to_string());
    result["adapter_payload"]["network_enforcement"] =
        Value::String("docker_internal_mint_gateway".to_string());
    result["adapter_payload"]["task_network_enforcement"] =
        Value::String("docker_internal_network".to_string());
    result["adapter_payload"]["agent_kwargs"] =
        serde_json::json!({"composition": "native_default"});
    result["adapter_payload"]["agent_allowed_hosts"] = serde_json::json!([mint_host]);
    for field in [
        "baseline_id",
        "row_id",
        "cohort_id",
        "provider_route_resolved",
        "provider_effort_resolved",
        "response_effort_attestation",
        "effort_source",
    ] {
        result["adapter_payload"]
            .as_object_mut()
            .unwrap()
            .remove(field);
    }
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["network_mode"] = Value::String("public".to_string());
    trial["transport_network_mode"] = Value::String("allowlist".to_string());
    trial["network_enforcement"] = Value::String("docker_internal_mint_gateway".to_string());
    trial["task_network_enforcement"] = Value::String("docker_internal_network".to_string());
    trial.as_object_mut().unwrap().remove("row_id");
    trial.as_object_mut().unwrap().remove("cohort_id");
    trial.as_object_mut().unwrap().remove("baseline_id");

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
    result["adapter_payload"]["failure_stage"] = Value::String("run".to_string());
    result["adapter_payload"]["failure_code"] =
        Value::String("provider_authentication_failed".to_string());
    let stage_path = root.join("stage-manifest.json");
    let mut stage: Value = serde_json::from_str(&fs::read_to_string(&stage_path).unwrap()).unwrap();
    let payload = result["adapter_payload"].clone();
    let summary = &mut stage["cells"]["cell-001"]["summary"];
    summary["cell_kind"] = payload["cell_kind"].clone();
    summary["composition"] = payload["composition"].clone();
    summary["model_requested"] = Value::Null;
    summary["effort_requested"] = Value::Null;
    summary["provider_route_resolved"] = Value::Null;
    summary["provider_effort_resolved"] = Value::Null;
    summary["default_resolution_source"] = Value::Null;
    summary["effort_source"] = Value::Null;
    summary["row_id"] = Value::Null;
    summary["cohort_id"] = Value::Null;
    summary["baseline_id"] = Value::Null;
    summary["agent_kwargs_base_digest"] = Value::String(json_digest(&json!({})));
    summary["agent_kwargs_digest"] = Value::String(json_digest(&payload["agent_kwargs"]));
    summary["agent_allowed_hosts_digest"] =
        Value::String(json_digest(&payload["agent_allowed_hosts"]));
    for field in [
        "profile_digest",
        "task_set_digest",
        "retry_policy_digest",
        "composition_digest",
        "mcp_digest",
        "tool_manifest_digest",
        "network_mode",
        "transport_network_mode",
        "network_enforcement",
        "task_network_enforcement",
    ] {
        summary[field] = payload[field].clone();
    }
    let stage_digest = json_digest(&stage);
    fs::write(&stage_path, serde_json::to_vec_pretty(&stage).unwrap()).unwrap();
    result["adapter_payload"]["stage_manifest_digest"] = Value::String(stage_digest.clone());
    request["adapter_payload"] = result["adapter_payload"].clone();
    trial["stage_manifest_digest"] = Value::String(stage_digest);
    fs::write(&request_path, serde_json::to_vec_pretty(&request).unwrap()).unwrap();
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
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
    assert_eq!(counts, (1, 1, 1));
    let run: (i64, String, i64) = conn
        .query_row(
            "SELECT n, cell_status, trusted FROM run_records",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(run, (0, "invalid".into(), 0));
    let task: (i64, Option<String>) = conn
        .query_row(
            "SELECT quality_eligible, reliability_failure_json FROM harbor_task_results",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(task.0, 0);
    assert!(task.1.is_some());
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
    assert_eq!(receipt["cell_kind"], "native_default");
    assert!(receipt["baseline_id"].is_null());
    assert_eq!(receipt["transport_network_mode"], "allowlist");
    assert_eq!(
        receipt["network_enforcement"],
        "docker_internal_mint_gateway"
    );
    assert_eq!(
        receipt["task_network_enforcement"],
        "docker_internal_network"
    );
    assert_eq!(receipt["failure_class"], "provider");
    assert_eq!(receipt["failure_stage"], "run");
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
    let tasks = show["harbor_tasks"]
        .as_array()
        .expect("reliability task projection");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["quality_eligible"], false);
    assert!(tasks[0]["reliability_failure"].is_object());
    assert_eq!(
        show["census_receipts"][0]["failure_code"],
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
fn harbor_ingest_maps_infrastructure_and_canonical_errors() {
    let source = fixture_root();
    for (code, status, class, stage, retryable) in [
        (
            "ambient_credentials_refused",
            "refused",
            "scope",
            "launch",
            false,
        ),
        ("sandbox_unavailable", "refused", "harness", "launch", false),
        (
            "filesystem_authority_refused",
            "refused",
            "scope",
            "launch",
            false,
        ),
        (
            "network_allowlist_refused",
            "refused",
            "route",
            "launch",
            false,
        ),
        (
            "credential_authority_refused",
            "refused",
            "scope",
            "launch",
            false,
        ),
        (
            "malformed_output",
            "malformed_output",
            "receipt",
            "collect",
            false,
        ),
        (
            "provider_authentication_failed",
            "execution_error",
            "provider",
            "run",
            false,
        ),
        (
            "provider_budget_exceeded",
            "execution_error",
            "provider",
            "run",
            false,
        ),
        (
            "provider_rate_limited",
            "execution_error",
            "provider",
            "run",
            true,
        ),
        (
            "provider_request_failed",
            "execution_error",
            "provider",
            "run",
            true,
        ),
        (
            "harbor_job_setup_failed",
            "execution_error",
            "harness",
            "launch",
            false,
        ),
        (
            "harbor_command_invalid",
            "execution_error",
            "harness",
            "launch",
            false,
        ),
        (
            "harbor_execution_failed",
            "execution_error",
            "harness",
            "run",
            false,
        ),
        (
            "output_limit_exceeded",
            "execution_error",
            "harness",
            "run",
            false,
        ),
        (
            "cpu_limit_exceeded",
            "execution_error",
            "harness",
            "run",
            false,
        ),
        (
            "transcript_unavailable",
            "execution_error",
            "receipt",
            "collect",
            false,
        ),
        (
            "storage_limit_exceeded",
            "refused",
            "harness",
            "launch",
            false,
        ),
        ("spawn_error", "execution_error", "harness", "run", false),
        ("timeout", "timeout", "timeout", "run", true),
        (
            "pipe_capture_error",
            "execution_error",
            "harness",
            "run",
            false,
        ),
        ("process_exit", "execution_error", "harness", "run", false),
    ] {
        let root = variant_root(
            &source,
            code,
            "trial.json",
            &format!("census-trial-{code}"),
            &format!("census-run-{code}"),
        );
        let result_path = root.join("result.json");
        let mut result: Value =
            serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
        result["status"] = Value::String(status.to_string());
        result["output"] = Value::Null;
        result["evidence"] = Value::Array(Vec::new());
        result["error"] = json!({
            "code": code,
            "message": "controlled infrastructure failure",
            "retryable": retryable,
            "detail": {}
        });
        fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        let db = root.join("runs.sqlite");
        let output = run_ingest(&root, &db, &root.join("trial.json"), &result_path, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["trial_status"], "reliability_failure");
        assert_eq!(receipt["failure_class"], class);
        assert_eq!(receipt["failure_stage"], stage);
        assert_eq!(receipt["failure_code"], code);
        let conn = Connection::open(&db).unwrap();
        let stored_retryable: i64 = conn
            .query_row(
                "SELECT retryable FROM runner_exchange_records LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_retryable != 0, retryable);
        let _ = fs::remove_dir_all(root);
    }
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
    grader["grader_digest"] = Value::String("a".repeat(64));
    grader["task_points"] = serde_json::json!(0.5);
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("exactly 0 or 1"));
    grader["task_points"] = serde_json::json!(0.0);
    fs::write(&grader_path, serde_json::to_vec_pretty(&grader).unwrap()).unwrap();
    let output = run_ingest(
        &root,
        &db,
        &root.join("trial.json"),
        &root.join("result.json"),
        Some(&grader_path),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("hard_pass"));
    let _ = fs::remove_dir_all(root);
}
#[test]
fn harbor_ingest_rejects_cross_cell_selector_swap() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "grader-selector-swap",
        "trial.json",
        "census-trial-grader-selector-swap",
        "census-run-grader-selector-swap",
    );
    let grader_path = root.join("grader.json");
    let mut grader: Value =
        serde_json::from_str(&fs::read_to_string(&grader_path).unwrap()).unwrap();
    grader["row_id"] = Value::String(digest('b'));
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
    assert!(String::from_utf8_lossy(&output.stderr).contains("row_id"));
    assert!(!db.exists());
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
    trial["verifier_result"]["rewards"]["reward"] = serde_json::json!(0.0);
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
fn harbor_ingest_rejects_contradictory_trial_and_result_failures_before_receipt() {
    let source = fixture_root();
    let root = variant_root(
        &source,
        "contradictory-failure-projection",
        "trial.json",
        "census-trial-contradictory-failure",
        "census-run-contradictory-failure",
    );
    let trial_path = root.join("trial.json");
    let mut trial: Value = serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
    trial["failure_class"] = Value::String("provider".to_string());
    trial["failure_stage"] = Value::String("launch".to_string());
    trial["failure_code"] = Value::String("provider_authentication_failed".to_string());
    fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();

    let result_path = root.join("result.json");
    let mut result: Value =
        serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
    result["adapter_payload"]["failure_class"] = Value::String("provider".to_string());
    result["adapter_payload"]["failure_stage"] = Value::String("launch".to_string());
    result["adapter_payload"]["failure_code"] = Value::String("provider_timeout".to_string());
    fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();

    let db = root.join("runs.sqlite");
    let output = run_ingest(
        &root,
        &db,
        &trial_path,
        &result_path,
        Some(&root.join("grader.json")),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("Harbor failure projections are contradictory"));
    assert!(
        !db.exists(),
        "contradictory failures must not create a receipt"
    );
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
fn census_cells_aggregate_three_tasks_and_refuse_mismatched_stage() {
    let source = fixture_root();
    let db = std::env::temp_dir().join(format!(
        "crucible-census-cell-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    let tasks = [
        ("task-a".to_string(), digest('a'), digest('1')),
        ("task-b".to_string(), digest('b'), digest('2')),
        ("task-c".to_string(), digest('c'), digest('3')),
    ];
    let set_digest = task_set_digest(
        &tasks
            .iter()
            .map(|(task, comparison, _)| (task.clone(), comparison.clone()))
            .collect::<Vec<_>>(),
    );
    let stage = "sha256:7f68b245bd52db6b3049118ea67a15664931a4ff67633c635bcf4309c7d2603a";
    let enriched_task_digests = [digest('4'), digest('5'), digest('6')];
    for (cell_id, composition) in [
        ("raw", "controlled_raw"),
        ("enriched", "controlled_enriched"),
    ] {
        for (index, (task_id, comparison_digest, task_digest)) in tasks.iter().enumerate() {
            let execution_digest = if cell_id == "enriched" {
                enriched_task_digests[index].as_str()
            } else {
                task_digest.as_str()
            };
            let root = cell_task_root(
                &source,
                &format!("{cell_id}-{index}"),
                cell_id,
                composition,
                (task_id, execution_digest, comparison_digest),
                (&set_digest, "cluster", &digest('4'), stage),
            );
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
            let _ = fs::remove_dir_all(root);
        }
    }
    let conn = Connection::open(&db).unwrap();
    let raw_task_digest: String = conn
        .query_row(
            "SELECT task_digest FROM harbor_task_results WHERE run_id = ?1 AND task_id = 'task-a'",
            ["harness-census-v0--raw"],
            |row| row.get(0),
        )
        .unwrap();
    let enriched_task_digest: String = conn
        .query_row(
            "SELECT task_digest FROM harbor_task_results WHERE run_id = ?1 AND task_id = 'task-a'",
            ["harness-census-v0--enriched"],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(raw_task_digest, enriched_task_digest);
    for cell_id in ["raw", "enriched"] {
        let run_id = format!("harness-census-v0--{cell_id}");
        let (n, trusted, status, tasks_count, receipts_count): (
            i64,
            i64,
            Option<String>,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT r.n, r.trusted, r.cell_status,
                    (SELECT COUNT(*) FROM harbor_task_results WHERE run_id = r.run_id),
                    (SELECT COUNT(*) FROM harness_census_receipts WHERE cell_run_id = r.run_id)
                 FROM run_records r WHERE r.run_id = ?1",
                [&run_id],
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
            (n, trusted, status.as_deref(), tasks_count, receipts_count),
            (3, 1, Some("complete"), 3, 3)
        );
    }
    let listed = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "list",
            "--db",
            db.to_str().unwrap(),
            "--benchmark",
            "harness-census-v0",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let runs: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let raw_config = runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| {
            run["config_id"]
                .as_str()
                .unwrap()
                .contains("controlled_raw")
        })
        .expect("raw cell run")["config_id"]
        .as_str()
        .unwrap()
        .to_string();
    let enriched_config = runs["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| {
            run["config_id"]
                .as_str()
                .unwrap()
                .contains("controlled_enriched")
        })
        .expect("enriched cell run")["config_id"]
        .as_str()
        .unwrap()
        .to_string();
    let compared = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "compare",
            "--db",
            db.to_str().unwrap(),
            "--benchmark",
            "harness-census-v0",
            "--left",
            &raw_config,
            "--right",
            &enriched_config,
            "--strict",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        compared.status.success(),
        "{}",
        String::from_utf8_lossy(&compared.stderr)
    );
    let comparison: Value = serde_json::from_slice(&compared.stdout).unwrap();
    assert_eq!(comparison["attribution"], "composition_delta");
    assert_eq!(comparison["common_tasks"], 3);
    assert!(comparison["paired"].is_object());

    let bad_first = cell_task_root(
        &source,
        "bad-0",
        "bad",
        "controlled_enriched",
        ("task-a", &tasks[0].2, &tasks[0].1),
        (&set_digest, "bad-cluster", &digest('7'), stage),
    );
    let bad_second = cell_task_root(
        &source,
        "bad-1",
        "bad",
        "controlled_enriched",
        ("task-b", &tasks[1].2, &tasks[1].1),
        (&set_digest, "bad-cluster", &digest('7'), stage),
    );
    for root in [&bad_first, &bad_second] {
        let output = run_ingest(
            root,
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
    }
    let bad_third = cell_task_root(
        &source,
        "bad-2",
        "bad",
        "controlled_enriched",
        ("task-c", &tasks[2].2, &tasks[2].1),
        (&set_digest, "bad-cluster", &digest('7'), &digest('a')),
    );
    let refused = run_ingest(
        &bad_third,
        &db,
        &bad_third.join("trial.json"),
        &bad_third.join("result.json"),
        Some(&bad_third.join("grader.json")),
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("canonical stage-manifest.json"));
    let _ = fs::remove_dir_all(bad_first);
    let _ = fs::remove_dir_all(bad_second);
    let _ = fs::remove_dir_all(bad_third);
    let _ = fs::remove_file(db);
}

#[test]
fn harbor_ingest_binds_receipt_to_stage_cell_and_selected_task() {
    let source = fixture_root();
    let matching = variant_root(
        &source,
        "stage-identity-match",
        "trial.json",
        "stage-identity-match-trial",
        "stage-identity-match-run",
    );
    let matching_db = matching.join("runs.sqlite");
    let accepted = run_ingest(
        &matching,
        &matching_db,
        &matching.join("trial.json"),
        &matching.join("result.json"),
        Some(&matching.join("grader.json")),
    );
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let _ = fs::remove_dir_all(&matching);

    fn reject_stage_variant(source: &Path, name: &str, mutate: fn(&mut Value), expected: &str) {
        let root = variant_root(
            source,
            name,
            "trial.json",
            &format!("{name}-trial"),
            &format!("{name}-run"),
        );
        let stage_path = root.join("stage-manifest.json");
        let mut stage: Value =
            serde_json::from_str(&fs::read_to_string(&stage_path).unwrap()).unwrap();
        mutate(&mut stage);
        let stage_digest = json_digest(&stage);
        fs::write(&stage_path, serde_json::to_vec(&stage).unwrap()).unwrap();
        let result_path = root.join("result.json");
        let mut result: Value =
            serde_json::from_str(&fs::read_to_string(&result_path).unwrap()).unwrap();
        result["adapter_payload"]["stage_manifest_digest"] = Value::String(stage_digest.clone());
        fs::write(&result_path, serde_json::to_vec_pretty(&result).unwrap()).unwrap();
        let trial_path = root.join("trial.json");
        let mut trial: Value =
            serde_json::from_str(&fs::read_to_string(&trial_path).unwrap()).unwrap();
        trial["stage_manifest_digest"] = Value::String(stage_digest);
        fs::write(&trial_path, serde_json::to_vec_pretty(&trial).unwrap()).unwrap();
        let db = root.join("runs.sqlite");
        let output = run_ingest(
            &root,
            &db,
            &trial_path,
            &result_path,
            Some(&root.join("grader.json")),
        );
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_dir_all(root);
    }
    reject_stage_variant(
        &source,
        "stage-identity-cell-substitution",
        |stage| {
            stage["cells"]["cell-001"]["summary"]["composition"] =
                Value::String("controlled_enriched".to_string());
        },
        "immutable stage cell",
    );
    reject_stage_variant(
        &source,
        "stage-identity-task-substitution",
        |stage| {
            stage["cells"]["cell-001"]["tasks"][0]["task_digest"] = Value::String(digest('9'));
        },
        "immutable stage task",
    );
    reject_stage_variant(
        &source,
        "stage-identity-tool-manifest-substitution",
        |stage| {
            stage["cells"]["cell-001"]["summary"]["tool_manifest_digest"] =
                Value::String(digest('0'));
        },
        "immutable stage cell",
    );
}

#[test]
fn runs_show_lists_quality_and_reliability_receipts_for_one_cell() {
    let source = fixture_root();
    let db = std::env::temp_dir().join(format!(
        "crucible-harness-census-detail-receipts-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    let tasks = [
        ("quality-a", digest('1'), digest('a')),
        ("quality-b", digest('2'), digest('b')),
        ("reliability", digest('3'), digest('c')),
    ];
    let task_pairs = tasks
        .iter()
        .map(|(task_id, _, comparison_digest)| ((*task_id).to_string(), comparison_digest.clone()))
        .collect::<Vec<_>>();
    let set_digest = task_set_digest(&task_pairs);
    let stage = digest('f');
    for (task_index, (task_id, task_digest, comparison_digest)) in tasks.iter().enumerate() {
        let root = if *task_id == "reliability" {
            reliability_cell_task_root(
                &source,
                "detail-reliability",
                "detail",
                "controlled_raw",
                (task_id, task_digest, comparison_digest),
                (&set_digest, "detail-cluster", &digest('4'), &stage),
            )
        } else {
            cell_task_root(
                &source,
                &format!("detail-quality-{task_index}"),
                "detail",
                "controlled_raw",
                (task_id, task_digest, comparison_digest),
                (&set_digest, "detail-cluster", &digest('4'), &stage),
            )
        };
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
        let _ = fs::remove_dir_all(root);
    }

    let show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "harness-census-v0--detail",
            "--json",
        ])
        .output()
        .expect("show census cell receipts");
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let detail: Value = serde_json::from_slice(&show.stdout).unwrap();
    let receipts = detail["census_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    let receipt_keys = receipts
        .iter()
        .map(|receipt| {
            (
                receipt["trial_status"].as_str().unwrap(),
                receipt["task_id"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        receipt_keys,
        vec![
            ("success", "quality-a"),
            ("success", "quality-b"),
            ("reliability_failure", "reliability"),
        ]
    );
    assert!(detail.get("census_receipt").is_none());

    let human = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            db.to_str().unwrap(),
            "harness-census-v0--detail",
        ])
        .output()
        .expect("show human census cell receipts");
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("census receipts 3"));
    assert!(stdout.contains("status=success  trial=trial-detail-quality-a  task=quality-a"));
    assert!(stdout.contains("status=success  trial=trial-detail-quality-b  task=quality-b"));
    assert!(stdout
        .contains("status=reliability_failure  trial=trial-detail-reliability  task=reliability"));
    assert!(stdout.contains("    failure class="));
    let reliability_db = std::env::temp_dir().join(format!(
        "crucible-harness-census-reliability-only-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&reliability_db);
    let reliability_task_digest = digest('c');
    let reliability_comparison_digest = digest('3');
    let reliability_set_digest = task_set_digest(&[(
        "reliability-only".to_string(),
        reliability_comparison_digest.clone(),
    )]);
    let reliability_root = reliability_cell_task_root(
        &source,
        "detail-reliability-only",
        "reliability-only-cell",
        "controlled_raw",
        (
            "reliability-only",
            &reliability_task_digest,
            &reliability_comparison_digest,
        ),
        (
            &reliability_set_digest,
            "reliability-only-cluster",
            &digest('5'),
            &stage,
        ),
    );
    let reliability_output = run_ingest(
        &reliability_root,
        &reliability_db,
        &reliability_root.join("trial.json"),
        &reliability_root.join("result.json"),
        Some(&reliability_root.join("grader.json")),
    );
    assert!(
        reliability_output.status.success(),
        "{}",
        String::from_utf8_lossy(&reliability_output.stderr)
    );
    let reliability_show = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "show",
            "--db",
            reliability_db.to_str().unwrap(),
            "harness-census-v0--reliability-only-cell",
            "--json",
        ])
        .output()
        .expect("show reliability-only census cell");
    assert!(reliability_show.status.success());
    let reliability_detail: Value = serde_json::from_slice(&reliability_show.stdout).unwrap();
    let reliability_receipts = reliability_detail["census_receipts"].as_array().unwrap();
    assert_eq!(reliability_receipts.len(), 1);
    assert_eq!(
        reliability_receipts[0]["trial_status"],
        "reliability_failure"
    );
    assert_eq!(reliability_receipts[0]["task_id"], "reliability-only");
    assert!(reliability_detail.get("census_receipt").is_none());
    let _ = fs::remove_dir_all(reliability_root);
    let _ = fs::remove_file(reliability_db);
    let _ = fs::remove_file(db);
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

#[test]
fn compare_census_cli_renders_declared_target_and_pair_status() {
    let db = std::env::temp_dir().join(format!(
        "crucible-harness-census-cli-target-{}.sqlite",
        std::process::id()
    ));
    let _ = fs::remove_file(&db);
    let json = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "compare-census",
            "--db",
            db.to_str().unwrap(),
            "--campaign-id",
            "missing-campaign",
            "--json",
        ])
        .output()
        .expect("render census comparison JSON");
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let value: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(value["target_delta"], 1.0);
    assert!(value.get("meets_target").is_none());
    assert!(value.get("resolvable_delta").is_none());

    let human = Command::new(env!("CARGO_BIN_EXE_crucible"))
        .args([
            "runs",
            "compare-census",
            "--db",
            db.to_str().unwrap(),
            "--campaign-id",
            "missing-campaign",
        ])
        .output()
        .expect("render census comparison report");
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("target    1.0000"));
    assert!(!stdout.contains("meets_target"));
    let _ = fs::remove_file(db);
}

#[test]
fn harbor_ingest_order_preserves_invalid_cell_and_terminal_attempts() {
    let source = fixture_root();
    let tasks = [
        ("quality-a", digest('1'), digest('a')),
        ("quality-b", digest('2'), digest('b')),
        ("reliability", digest('3'), digest('c')),
    ];
    let task_pairs = tasks
        .iter()
        .map(|(task_id, _, comparison)| ((*task_id).to_string(), comparison.clone()))
        .collect::<Vec<_>>();
    let task_set = task_set_digest(&task_pairs);
    let context_digest = digest('4');
    let stage_manifest_digest = digest('f');
    let cell_identity = (
        task_set.as_str(),
        "order-cluster",
        context_digest.as_str(),
        stage_manifest_digest.as_str(),
    );
    let mut snapshots = Vec::new();

    for (name, order) in [
        ("reliability-first", [2usize, 0, 1]),
        ("quality-first", [0usize, 1, 2]),
    ] {
        let db = std::env::temp_dir().join(format!(
            "crucible-harbor-order-{name}-{}.sqlite",
            std::process::id()
        ));
        let _ = fs::remove_file(&db);
        let roots = [
            cell_task_root(
                &source,
                &format!("{name}-quality-a"),
                "order-cell",
                "controlled_raw",
                (tasks[0].0, &tasks[0].1, &tasks[0].2),
                cell_identity,
            ),
            cell_task_root(
                &source,
                &format!("{name}-quality-b"),
                "order-cell",
                "controlled_raw",
                (tasks[1].0, &tasks[1].1, &tasks[1].2),
                cell_identity,
            ),
            reliability_cell_task_root(
                &source,
                &format!("{name}-reliability"),
                "order-cell",
                "controlled_raw",
                (tasks[2].0, &tasks[2].1, &tasks[2].2),
                cell_identity,
            ),
        ];
        for index in order {
            let root = &roots[index];
            let output = run_ingest(
                root,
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
        }

        let conn = Connection::open(&db).unwrap();
        let attempts = conn
            .prepare(
                "SELECT task_id, status, outcome, quality_eligible
                 FROM eval_attempts ORDER BY task_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(attempts.len(), 3);
        assert!(attempts.iter().all(|(_, status, _, _)| matches!(
            status.as_str(),
            "completed" | "failed" | "invalid"
        )));
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM eval_attempt_events WHERE status = 'executing'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            3
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM eval_attempt_events
                 WHERE status IN ('completed', 'failed', 'invalid')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            3
        );

        let cell: (String, i64, i64, i64) = conn
            .query_row(
                "SELECT cell_status, n, trusted,
                        (SELECT COUNT(*) FROM harbor_task_results WHERE run_id = run_records.run_id)
                 FROM run_records",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(cell, ("invalid".into(), 2, 0, 3));

        let task_rows = conn
            .prepare(
                "SELECT task_id, quality_eligible,
                        COALESCE(reliability_failure_json, '')
                 FROM harbor_task_results ORDER BY task_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(task_rows.len(), 3);
        assert_eq!(
            task_rows
                .iter()
                .filter(|(_, quality_eligible, _)| *quality_eligible != 0)
                .count(),
            2
        );
        assert_eq!(task_rows[2].0, "reliability");
        assert_eq!(task_rows[2].1, 0);
        assert!(!task_rows[2].2.is_empty());
        snapshots.push((attempts, task_rows));

        for root in roots {
            let _ = fs::remove_dir_all(root);
        }
        let _ = fs::remove_file(db);
    }

    assert_eq!(snapshots[0], snapshots[1]);
}
