#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

use super::cas::{
    ensure_cas_staging_ancestry_with_sync, publish_staged_objects_with_sync, MAX_ARTIFACT_BYTES,
};
use super::*;
use crate::run_store::ledger::attempts::register_attempt;
use crate::run_store::ledger::tests::{completed, registration, scratch};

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

#[cfg(unix)]
#[test]
fn concurrent_leaf_replacement_after_open_cannot_redirect_ingestion() {
    let root = scratch("artifact-source-replacement");
    let source_root = root.join("source");
    let cas = root.join("cas");
    fs::create_dir(&source_root).unwrap();
    let artifacts = completed(&source_root).artifacts;
    let source = source_root.join("evidence.txt");
    let outside = root.join("outside.txt");
    fs::write(&outside, b"outside bytes").unwrap();

    let replaced_source = source.clone();
    let replacement = outside.clone();
    let mut created = Vec::new();
    let (references, missing) = ingest_artifacts_after_open(
        &source_root,
        &cas,
        &artifacts,
        &mut created,
        move |opened| {
            assert_eq!(opened, replaced_source);
            let source = replaced_source.clone();
            let replacement = replacement.clone();
            std::thread::spawn(move || {
                fs::remove_file(&source).unwrap();
                std::os::unix::fs::symlink(&replacement, &source).unwrap();
            })
            .join()
            .unwrap();
            Ok(())
        },
    )
    .unwrap();

    assert!(missing.is_empty());
    assert_eq!(references.len(), 1);
    publish_staged_objects(&mut created).unwrap();
    remove_staged_objects(&created).unwrap();
    let object = cas_path(&cas, &references[0].sha256).unwrap();
    assert_eq!(fs::read(object).unwrap(), b"durable evidence");
    assert_eq!(fs::read(outside).unwrap(), b"outside bytes");
}

#[cfg(unix)]
#[test]
fn artifact_source_walk_rejects_symlinks_at_root_component_and_leaf() {
    let root = scratch("artifact-source-symlinks");
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    let artifacts = completed(&outside).artifacts;

    let source_link = root.join("source-link");
    std::os::unix::fs::symlink(&outside, &source_link).unwrap();
    let root_cas = root.join("root-cas");
    let mut created = Vec::new();
    assert!(ingest_artifacts(&source_link, &root_cas, &artifacts, &mut created).is_err());
    assert!(created.is_empty());
    assert!(!root_cas.exists());

    let source_root = root.join("source");
    fs::create_dir(&source_root).unwrap();
    let mut nested_artifacts = completed(&source_root).artifacts;
    nested_artifacts[0].path = "nested/evidence.txt".into();
    std::os::unix::fs::symlink(&outside, source_root.join("nested")).unwrap();
    let nested_cas = root.join("nested-cas");
    assert!(ingest_artifacts(&source_root, &nested_cas, &nested_artifacts, &mut created).is_err());
    assert!(created.is_empty());
    assert!(!nested_cas.exists());

    fs::remove_file(source_root.join("evidence.txt")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("evidence.txt"),
        source_root.join("evidence.txt"),
    )
    .unwrap();
    let mut leaf_artifacts = nested_artifacts;
    leaf_artifacts[0].path = "evidence.txt".into();
    let leaf_cas = root.join("leaf-cas");
    assert!(ingest_artifacts(&source_root, &leaf_cas, &leaf_artifacts, &mut created).is_err());
    assert!(created.is_empty());
    assert!(!leaf_cas.exists());
}

#[cfg(unix)]
#[test]
fn artifact_ingestion_rejects_directories_sockets_and_devices() {
    let root = scratch("artifact-source-kinds");
    let source_root = root.join("source");
    fs::create_dir(&source_root).unwrap();
    let mut artifacts = completed(&source_root).artifacts;
    let mut created = Vec::new();

    fs::create_dir(source_root.join("directory")).unwrap();
    artifacts[0].path = "directory".into();
    let directory_cas = root.join("directory-cas");
    assert!(ingest_artifacts(&source_root, &directory_cas, &artifacts, &mut created).is_err());
    assert!(created.is_empty());
    assert!(!directory_cas.exists());

    let socket_path = source_root.join("socket");
    let _socket = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    artifacts[0].path = "socket".into();
    let socket_cas = root.join("socket-cas");
    assert!(ingest_artifacts(&source_root, &socket_cas, &artifacts, &mut created).is_err());
    assert!(created.is_empty());
    assert!(!socket_cas.exists());

    #[cfg(target_os = "linux")]
    {
        artifacts[0].path = "null".into();
        let device_cas = root.join("device-cas");
        assert!(ingest_artifacts(
            std::path::Path::new("/dev"),
            &device_cas,
            &artifacts,
            &mut created
        )
        .is_err());
        assert!(created.is_empty());
        assert!(!device_cas.exists());
    }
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
fn fifo_artifact_is_rejected_without_waiting_for_a_writer() {
    let root = scratch("artifact-fifo");
    let cas = root.join("cas");
    let fifo = root.join("evidence.fifo");
    let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
    let mut artifacts = completed(&root).artifacts;
    artifacts[0].path = "evidence.fifo".into();

    let worker_root = root.clone();
    let worker_cas = cas.clone();
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut created = Vec::new();
        let result = ingest_artifacts(&worker_root, &worker_cas, &artifacts, &mut created)
            .map(|_| ())
            .map_err(|error| format!("{error:#}"));
        sender.send((result, created.len())).unwrap();
    });

    let (result, created) = receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("FIFO ingestion blocked waiting for a writer");
    worker.join().unwrap();
    assert!(result.unwrap_err().contains("is not a regular file"));
    assert_eq!(created, 0);
    assert!(!cas.exists());
}

#[test]
fn oversized_missing_digest_artifact_is_not_published() {
    let root = scratch("artifact-oversized");
    let cas = root.join("cas");
    let artifacts = completed(&root).artifacts;
    fs::OpenOptions::new()
        .write(true)
        .open(root.join("evidence.txt"))
        .unwrap()
        .set_len(MAX_ARTIFACT_BYTES + 1)
        .unwrap();
    let mut created = Vec::new();

    let error = ingest_artifacts(&root, &cas, &artifacts, &mut created).unwrap_err();

    assert!(format!("{error:#}").contains("exceeds maximum size"));
    assert!(created.is_empty());
    assert!(!cas.join("sha256").exists());
}

#[test]
fn bounded_missing_digest_artifact_imports_unchanged() {
    let root = scratch("artifact-bounded");
    let cas = root.join("cas");
    let artifacts = completed(&root).artifacts;
    let mut created = Vec::new();

    let (references, missing) = ingest_artifacts(&root, &cas, &artifacts, &mut created).unwrap();
    publish_staged_objects(&mut created).unwrap();
    remove_staged_objects(&created).unwrap();

    assert!(missing.is_empty());
    assert_eq!(references.len(), 1);
    assert_eq!(
        references[0].size_bytes,
        u64::try_from(b"durable evidence".len()).unwrap()
    );
    let object = cas_path(&cas, &references[0].sha256).unwrap();
    assert_eq!(fs::read(object).unwrap(), b"durable evidence");
}
