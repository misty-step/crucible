use super::*;
use crate::run_store::ledger::artifacts::hash_file;
use crate::run_store::ledger::maintenance::verify;
use crate::run_store::ledger::query::show_attempt;
use crate::run_store::ledger::tests::{manifest_replay_fixture, scratch};
use rusqlite::Connection;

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
                "source":"test","benchmark_id":"bench","status":"completed","outcome":"fail","quality_eligible":true,
                "score":{"successes":0,"sample_size":1,"point":0.0},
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
