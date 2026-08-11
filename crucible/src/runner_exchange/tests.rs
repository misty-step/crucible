use super::harbor::content_ref;
use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};

static COUNTER: AtomicU32 = AtomicU32::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_root(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "crucible-exchange-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    root
}
fn clean_environment() {
    for name in AMBIENT_CREDENTIALS {
        std::env::remove_var(name);
    }
}
fn make_executable(root: &Path, name: &str, body: &str) {
    let path = root.join("workspace").join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}
fn valid_child_result(artifact: &str, content: &[u8]) -> String {
    let mut result: Value = serde_json::from_str(include_str!(
        "../../../crucible-core/tests/fixtures/runner-exchange/generic-result.json"
    ))
    .unwrap();
    let mut hasher = Sha256::new();
    hasher.update(content);
    result["output"]["primary_artifact"] = json!(artifact);
    result["evidence"] = json!([{"kind":"final_state","path":artifact,"sha256":format!("{:x}", hasher.finalize()),"media_type":"text/plain"}]);
    serde_json::to_string(&result).unwrap()
}
fn request(root: &Path, executable: &str) -> RunnerExchangeRequest {
    let mut request: RunnerExchangeRequest = serde_json::from_str(include_str!(
        "../../../crucible-core/tests/fixtures/runner-exchange/generic-request.json"
    ))
    .unwrap();
    request.authority.network = NetworkAuthority::Deny;
    request.authority.credential_refs.clear();
    request.authority.allowed_hosts.clear();
    request.input.workspace = "workspace".to_string();
    request.input.instruction = Some("workspace/task.txt".to_string());
    request.authority.filesystem_roots = vec!["workspace".to_string()];
    request.trust.require_cost = false;
    request.trust.require_response_model = false;
    request.adapter_payload = json!({"executable": executable, "args": []});
    std::fs::write(root.join("workspace/task.txt"), "task\n").unwrap();
    if let Ok(path) = resolve_existing_declared_path(
        &root.canonicalize().unwrap(),
        &format!("workspace/{executable}"),
    ) {
        request.adapter.digest = format!("sha256:{}", sha256_file(&path).unwrap());
    }
    request.input.digest = format!(
        "sha256:{}",
        input_snapshot_digest(&root.join("workspace")).unwrap()
    );
    request
}

#[test]
fn process_success_emits_timing_models_usage_and_transcript_evidence() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("success");
    let content = b"done\n";
    make_executable(
            &root,
            "runner.sh",
            "printf 'done\\n' > final.txt\nwhile IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\"; done < result.json",
        );
    let mut request = request(&root, "runner.sh");
    let mut child: Value =
        serde_json::from_str(&valid_child_result("workspace/final.txt", content)).unwrap();
    child["adapter"]["digest"] = json!(request.adapter.digest);
    std::fs::write(
        root.join("workspace/result.json"),
        serde_json::to_vec(&child).unwrap(),
    )
    .unwrap();
    request.input.digest = format!(
        "sha256:{}",
        input_snapshot_digest(&root.join("workspace")).unwrap()
    );
    request.trust.required_evidence_kinds =
        vec!["final_state".to_string(), "transcript".to_string()];
    request.trust.require_transcript = true;
    request.trust.require_usage = true;
    request.trust.require_cost = true;
    request.trust.require_response_model = true;
    let result = execute_request(&root, None, &request).unwrap();
    result
        .validate_against(&request)
        .expect("driver result conforms");
    assert_eq!(result.status, ExchangeStatus::Success);
    assert!(result.usage.as_ref().unwrap().latency_ms > 0);
    assert_eq!(result.extra["exit_code"], json!(0));
    assert_eq!(result.extra["served_model"], json!("example-model"));
    let sealed = result
        .output
        .as_ref()
        .expect("output")
        .primary_artifact
        .clone();
    assert!(sealed.contains("workspace/.crucible/evidence/"));
    std::fs::write(root.join("workspace/final.txt"), "tampered").unwrap();
    assert_eq!(std::fs::read(root.join(sealed)).unwrap(), content);
    let transcript = result
        .evidence
        .iter()
        .find(|e| e.kind == "transcript")
        .unwrap();
    let transcript_json: Value =
        serde_json::from_slice(&std::fs::read(root.join(&transcript.path)).unwrap()).unwrap();
    let mut expected_stdout = std::fs::read(root.join("workspace/result.json")).unwrap();
    expected_stdout.push(b'\n');
    assert_eq!(
        transcript_json["stdout_bytes_b64"],
        base64_encode(&expected_stdout)
    );
    assert_eq!(transcript_json["stderr_bytes_b64"], "");
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(root.join(&transcript.path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
}
#[test]
fn timeout_is_explicit_and_cleans_transcript_artifacts() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("timeout");
    make_executable(&root, "sleep.sh", "while :; do :; done");
    let mut request = request(&root, "sleep.sh");
    request.limits.timeout_ms = 100;
    request.limits.cpu_millicores = 1_000;
    let result = execute_request(&root, None, &request).unwrap();
    assert_eq!(result.status, ExchangeStatus::Timeout);
    assert_eq!(result.error.unwrap().code, "timeout");
    assert!(result.evidence.is_empty());
    assert!(!root.join("workspace/.crucible").exists());
}
#[test]
fn malformed_child_output_is_explicit() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("malformed");
    make_executable(&root, "runner.sh", "printf 'not-json'");
    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
    assert_eq!(
        result.status,
        ExchangeStatus::MalformedOutput,
        "{:?}",
        result.error
    );
    assert_eq!(result.error.unwrap().code, "malformed_output");
    assert!(result.evidence.is_empty());
    assert!(!root.join("workspace/.crucible").exists());
}
#[test]
fn authority_escape_is_refused_before_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("authority");
    make_executable(&root, "safe.sh", "printf escaped > ../escaped-marker");
    let result = execute_request(&root, None, &request(&root, "../escape.sh")).unwrap();
    assert_eq!(result.status, ExchangeStatus::Refused);
    assert_eq!(result.error.unwrap().code, "authority_refused");
    assert!(!root.join("escaped-marker").exists());
}
#[test]
fn ambient_credentials_are_refused_without_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    std::env::set_var("OPENROUTER_API_KEY", "ambient-test-value");
    let root = temp_root("ambient");
    make_executable(&root, "runner.sh", "printf spawned > marker.txt");
    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
    clean_environment();
    assert_eq!(result.status, ExchangeStatus::Refused);
    assert_eq!(result.error.unwrap().code, "ambient_credentials_refused");
    assert!(!root.join("workspace/marker.txt").exists());
}
#[test]
fn declared_input_and_executable_digests_are_verified_before_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("declared-digest");
    make_executable(&root, "runner.sh", "printf spawned > marker.txt");
    let mut input_bad = request(&root, "runner.sh");
    input_bad.input.digest = format!("sha256:{}", "0".repeat(64));
    let input_result = execute_request(&root, None, &input_bad).unwrap();
    assert_eq!(input_result.error.unwrap().code, "input_digest_mismatch");
    let mut executable_bad = request(&root, "runner.sh");
    executable_bad.adapter.digest = format!("sha256:{}", "0".repeat(64));
    let executable_result = execute_request(&root, None, &executable_bad).unwrap();
    assert_eq!(
        executable_result.error.unwrap().code,
        "executable_digest_mismatch"
    );
    assert!(!root.join("workspace/marker.txt").exists());
}

#[test]
fn evidence_digest_mismatch_is_rejected() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("digest");
    let content = b"done\n";
    make_executable(
        &root,
        "runner.sh",
        "printf 'done\\n' > final.txt\nwhile IFS= read -r line || [ -n \"$line\" ]; do printf '%s\\n' \"$line\"; done < result.json",
    );
    let mut request = request(&root, "runner.sh");
    let mut child: Value =
        serde_json::from_str(&valid_child_result("workspace/final.txt", content)).unwrap();
    child["adapter"]["digest"] = json!(request.adapter.digest);
    child["evidence"][0]["sha256"] = json!("0".repeat(64));
    std::fs::write(
        root.join("workspace/result.json"),
        serde_json::to_vec(&child).unwrap(),
    )
    .unwrap();
    request.input.digest = format!(
        "sha256:{}",
        input_snapshot_digest(&root.join("workspace")).unwrap()
    );
    let result = execute_request(&root, None, &request).unwrap();
    assert_eq!(result.status, ExchangeStatus::MalformedOutput);
    let error = result.error.expect("evidence digest error");
    assert_eq!(error.code, "invalid_evidence");
    let validation = error
        .detail
        .get("validation")
        .and_then(Value::as_str)
        .expect("evidence validation detail");
    assert!(validation.contains("evidence workspace/final.txt digest mismatch"));
}
#[test]
fn output_limit_is_enforced_while_process_runs() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("output-limit");
    make_executable(&root, "runner.sh", "while :; do printf x; done");
    let mut request = request(&root, "runner.sh");
    request.limits.max_output_bytes = 128;
    let result = execute_request(&root, None, &request).unwrap();
    assert_eq!(result.status, ExchangeStatus::ExecutionError);
    assert_eq!(result.error.unwrap().code, "output_limit_exceeded");
    assert!(result.evidence.is_empty());
    assert!(!root.join("workspace/.crucible").exists());
}
#[test]
fn completed_process_cannot_hide_cpu_budget_overrun() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("cpu-final-observation");
    make_executable(
        &root,
        "runner.sh",
        "i=0; while [ \"$i\" -lt 200000 ]; do i=$((i + 1)); done",
    );
    let mut request = request(&root, "runner.sh");
    request.limits.timeout_ms = 10_000;
    request.limits.cpu_millicores = 1;

    let result = execute_request(&root, None, &request).unwrap();

    assert_eq!(result.status, ExchangeStatus::ExecutionError);
    assert_eq!(result.error.unwrap().code, "cpu_limit_exceeded");
}
#[test]
fn transcript_write_is_valid_json_and_no_follow() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("transcript-safety");
    let target = root.join("outside-transcript");
    std::fs::write(&target, "keep").unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join(".crucible")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, workspace.join(TRANSCRIPT_RELATIVE)).unwrap();
    #[cfg(not(unix))]
    std::fs::write(workspace.join(TRANSCRIPT_RELATIVE), "keep").unwrap();
    let path = workspace.join(TRANSCRIPT_RELATIVE);
    let write = write_transcript(&path, b"line\n\xff", b"err");
    #[cfg(unix)]
    assert!(write.is_err());
    #[cfg(unix)]
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    #[cfg(not(unix))]
    assert!(write.is_ok());
    #[cfg(not(unix))]
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap()
            ["stdout_bytes_b64"],
        "bGluZQr/"
    );
}

#[test]
fn transcript_destination_is_exclusive_and_driver_owned() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("transcript-exclusive");
    let workspace = root.join("workspace");
    let path = workspace.join(TRANSCRIPT_RELATIVE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"keep").unwrap();
    let error = write_transcript(&path, b"new", b"").unwrap_err();
    assert!(error.to_string().contains("exist"));
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");

    let fresh = workspace.join(".crucible/fresh-transcript.json");
    write_transcript(&fresh, b"new", b"").unwrap();
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(fresh).unwrap().permissions().mode() & 0o777,
        0o400
    );
}

#[cfg(unix)]
#[test]
fn cleanup_repairs_read_only_invocation_artifacts() {
    let _guard = ENV_LOCK.lock().unwrap();
    let root = temp_root("cleanup-readonly");
    let artifacts = root.join("workspace/.crucible");
    std::fs::create_dir_all(artifacts.join("nested")).unwrap();
    std::fs::write(artifacts.join("nested/evidence"), b"partial").unwrap();
    std::fs::set_permissions(
        artifacts.join("nested/evidence"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::set_permissions(
        artifacts.join("nested"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(0o000)).unwrap();

    cleanup_invocation_artifacts(&artifacts);

    assert!(!artifacts.exists());
}

#[test]
fn aggregate_transcript_and_evidence_quota_is_typed_and_cleaned() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("aggregate-storage");
    let content = vec![0u8; 700 * 1024];
    make_executable(&root, "runner.sh", "while IFS= read -r line || [ -n \"$line\" ]; do printf \"%s\\n\" \"$line\"; done < result.json");
    let mut request = request(&root, "runner.sh");
    request.limits.storage_mb = 1;
    let mut child: Value =
        serde_json::from_str(&valid_child_result("workspace/final.bin", &content)).unwrap();
    child["adapter"]["digest"] = json!(request.adapter.digest);
    std::fs::write(
        root.join("workspace/result.json"),
        serde_json::to_vec(&child).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("workspace/final.bin"), &content).unwrap();
    request.input.digest = format!(
        "sha256:{}",
        input_snapshot_digest(&root.join("workspace")).unwrap()
    );

    let result = execute_request(&root, None, &request).unwrap();

    assert_eq!(
        result.status,
        ExchangeStatus::ExecutionError,
        "error={:?}",
        result.error
    );
    assert_eq!(
        result.error.as_ref().unwrap().code,
        "storage_limit_exceeded",
        "error={:?}",
        result.error
    );
    assert!(result.error.as_ref().unwrap().retryable);
    assert!(result.evidence.is_empty());
    assert!(!root.join("workspace/.crucible").exists());
}

#[test]
fn storage_budget_preserves_zero_and_overflow() {
    assert!(StorageBudget::new(0, 1).is_err());
    let mut budget = StorageBudget {
        limit: u64::MAX,
        used: u64::MAX - 1,
    };
    assert!(budget.commit(2).is_err());
}

#[test]
fn preexisting_driver_state_is_refused_before_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("preexisting-driver-state");
    make_executable(&root, "runner.sh", "printf spawned > marker.txt");
    std::fs::create_dir_all(root.join("workspace/.crucible")).unwrap();
    std::fs::write(root.join("workspace/.crucible/config"), "stale").unwrap();

    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();

    assert_eq!(result.status, ExchangeStatus::Refused);
    assert_eq!(result.error.unwrap().code, "workspace_not_fresh");
    assert!(!root.join("workspace/marker.txt").exists());
}

#[test]
fn child_environment_is_workspace_local() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("env-isolation");
    make_executable(
        &root,
        "runner.sh",
        "printf '%s' \"$HOME\" > home-value.txt
printf '%s' \"$XDG_CONFIG_HOME\" > config-value.txt
printf not-json",
    );
    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
    assert_eq!(result.status, ExchangeStatus::MalformedOutput);
    let workspace = std::fs::canonicalize(root.join("workspace")).unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.join("home-value.txt")).unwrap(),
        workspace.join(".crucible/home").display().to_string()
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("config-value.txt")).unwrap(),
        workspace.join(".crucible/config").display().to_string()
    );
}

#[test]
fn preexisting_workspace_symlink_is_refused_before_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("workspace-symlink");
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::remove_dir(root.join("workspace")).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("workspace")).unwrap();
        let mut request: RunnerExchangeRequest = serde_json::from_str(include_str!(
            "../../../crucible-core/tests/fixtures/runner-exchange/generic-request.json"
        ))
        .unwrap();
        request.input.workspace = "workspace".to_string();
        request.authority.filesystem_roots = vec!["workspace".to_string()];
        request.authority.network = NetworkAuthority::Deny;
        request.authority.allowed_hosts.clear();
        request.authority.credential_refs.clear();
        let result = execute_request(&root, None, &request).unwrap();
        assert_eq!(result.status, ExchangeStatus::Refused);
        assert_eq!(result.error.unwrap().code, "filesystem_authority_refused");
        assert!(!outside.join("task.txt").exists());
    }
}
#[test]
fn repeated_invocations_keep_declared_workspaces_disjoint() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let first = temp_root("disjoint-a");
    let second = temp_root("disjoint-b");
    make_executable(
        &first,
        "runner.sh",
        "printf first > marker.txt
printf not-json",
    );
    make_executable(
        &second,
        "runner.sh",
        "printf second > marker.txt
printf not-json",
    );
    let first_result = execute_request(&first, None, &request(&first, "runner.sh")).unwrap();
    let second_result = execute_request(&second, None, &request(&second, "runner.sh")).unwrap();
    assert_eq!(first_result.status, ExchangeStatus::MalformedOutput);
    assert_eq!(second_result.status, ExchangeStatus::MalformedOutput);
    assert_eq!(
        std::fs::read_to_string(first.join("workspace/marker.txt")).unwrap(),
        "first"
    );
    assert_eq!(
        std::fs::read_to_string(second.join("workspace/marker.txt")).unwrap(),
        "second"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_under_users_remains_executable() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let current = std::env::current_dir().unwrap().canonicalize().unwrap();
    if !current.starts_with("/Users") {
        return;
    }
    let root = current.join("target/runner-exchange-users-workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::fs::write(root.join("outside-secret.txt"), "secret").unwrap();
    make_executable(
            &root,
            "runner.sh",
            "if IFS= read -r _ < ../outside-secret.txt; then printf leaked > marker.txt; else printf denied > marker.txt; fi\nprintf not-json",
        );

    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();

    assert_eq!(
        result.status,
        ExchangeStatus::MalformedOutput,
        "{:?}",
        result.error
    );
    assert_eq!(
        std::fs::read_to_string(root.join("workspace/marker.txt")).unwrap(),
        "denied"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn forked_descendant_cannot_escape_runner_cleanup() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("fork-deny");
    make_executable(
        &root,
        "runner.sh",
        "(/bin/sh -c 'printf escaped > escaped-marker') &\nprintf not-json",
    );

    let result = execute_request(&root, None, &request(&root, "runner.sh")).unwrap();
    thread::sleep(Duration::from_millis(50));

    assert_ne!(result.status, ExchangeStatus::Success);
    assert!(!root.join("workspace/escaped-marker").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn deny_network_authority_blocks_loopback_connections() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let denied_root = temp_root("network-deny");
    std::fs::copy("/usr/bin/nc", denied_root.join("workspace/nc")).unwrap();
    let mut denied_request = request(&denied_root, "nc");
    denied_request.adapter_payload = json!({
        "executable": "nc",
        "args": ["-z", "127.0.0.1", port.to_string()]
    });
    denied_request.adapter.digest = format!(
        "sha256:{}",
        sha256_file(&denied_root.join("workspace/nc")).unwrap()
    );
    denied_request.input.digest = format!(
        "sha256:{}",
        input_snapshot_digest(&denied_root.join("workspace")).unwrap()
    );
    let denied = execute_request(&denied_root, None, &denied_request).unwrap();
    assert_eq!(denied.status, ExchangeStatus::ExecutionError);
    assert_eq!(denied.error.unwrap().code, "process_exit");
}

#[test]
fn anonymous_network_is_refused_before_spawn() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("network-anonymous-refused");
    make_executable(&root, "runner.sh", "printf spawned > marker.txt");
    let mut request = request(&root, "runner.sh");
    request.authority.network = NetworkAuthority::Anonymous;

    let result = execute_request(&root, None, &request).unwrap();

    assert_eq!(result.status, ExchangeStatus::Refused);
    assert_eq!(result.error.unwrap().code, "anonymous_network_refused");
    assert!(!root.join("workspace/marker.txt").exists());
}

#[test]
fn network_authority_profile_matches_declared_mode() {
    let workspace = Path::new("/tmp/crucible-exchange-profile-workspace");
    let executable_root = Path::new("/tmp/crucible-runner-adapter-test");
    let deny = sandbox_profile(workspace, executable_root, NetworkAuthority::Deny);
    let anonymous = sandbox_profile(workspace, executable_root, NetworkAuthority::Anonymous);
    assert!(deny.contains("(deny network*)"));
    assert!(!deny.contains("(allow network-outbound)"));
    assert!(anonymous.contains("(allow network-outbound)"));
    assert!(!anonymous.contains("(deny network*)"));
    assert!(deny.contains("(deny process-fork)"));
    assert!(anonymous.contains("(deny process-fork)"));
    assert!(deny.contains("/tmp/crucible-runner-adapter-test"));
}

#[test]
fn huge_timeout_is_refused_without_overflow() {
    let _guard = ENV_LOCK.lock().unwrap();
    clean_environment();
    let root = temp_root("huge-timeout");
    make_executable(&root, "runner.sh", "printf spawned > marker.txt");
    let mut request = request(&root, "runner.sh");
    request.limits.timeout_ms = u64::MAX;
    let result = execute_request(&root, None, &request).unwrap();
    assert_eq!(result.status, ExchangeStatus::Refused);
    assert_eq!(result.error.unwrap().code, "timeout_limit_unenforceable");
    assert!(!root.join("workspace/marker.txt").exists());
}

#[cfg(unix)]
#[test]
fn cleanup_does_not_chmod_or_follow_symlink_targets() {
    let _guard = ENV_LOCK.lock().unwrap();
    let root = temp_root("cleanup-symlink-target");
    let artifacts = root.join("workspace/.crucible");
    std::fs::create_dir_all(&artifacts).unwrap();
    let target = root.join("outside-target");
    std::fs::write(&target, b"keep-target").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&target, artifacts.join("target-link")).unwrap();

    cleanup_invocation_artifacts(&artifacts);

    assert!(!artifacts.exists());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep-target");
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn content_ref_preserves_digest_and_confines_paths() {
    let root = temp_root("content-ref");
    let path = root.join("workspace/evidence.txt");
    std::fs::write(&path, b"").unwrap();

    assert_eq!(
        content_ref(&root, &path).unwrap(),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855@workspace/evidence.txt"
    );

    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    std::fs::write(&outside, b"").unwrap();
    let error = content_ref(&root, &outside).unwrap_err().to_string();
    assert!(error.contains("escapes ingest root"));
    let _ = std::fs::remove_file(outside);
}
#[test]
fn harbor_observed_effort_prefers_response_attestation() {
    assert_eq!(
        super::harbor::observed_harbor_reasoning_effort(Some("observed"), Some("resolved")),
        Some("observed".to_string())
    );
}

#[test]
fn harbor_observed_effort_falls_back_only_to_resolved_effort() {
    assert_eq!(
        super::harbor::observed_harbor_reasoning_effort(None, Some("resolved")),
        Some("resolved".to_string())
    );
    assert_eq!(
        super::harbor::observed_harbor_reasoning_effort(None, None),
        None
    );
}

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
fn provider_launch_observes_committed_runner_exchange_registration() {
    let root = temp_root("ledger-registration-order");
    let db = root.join("runner-exchange.sqlite");
    let registration = super::ledger_registration(&request(&root, "runner.sh")).unwrap();
    crate::run_store::ledger::register_attempt(&db, &registration).unwrap();

    let conn = rusqlite::Connection::open(&db).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM eval_attempts WHERE attempt_id = ?1",
            [&registration.identity.attempt_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "registered");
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
    assert_eq!(timeout_outcome.status, "failed");
    assert_eq!(timeout_outcome.outcome, "unknown");
    assert_eq!(timeout_outcome.failure_class.as_deref(), Some("timeout"));
    assert_eq!(timeout_outcome.failure_code.as_deref(), Some("timeout"));
    assert_eq!(timeout_outcome.retryable, Some(true));

    let refused = super::refusal_result(
        &request,
        "invalid_request",
        "request is malformed",
        serde_json::json!({}),
        None,
    );
    let refused_outcome = super::ledger_outcome(&refused).unwrap();
    assert_eq!(refused_outcome.status, "invalid");
    assert_eq!(refused_outcome.outcome, "unknown");
    assert_eq!(refused_outcome.failure_class.as_deref(), Some("refused"));
    assert_eq!(
        refused_outcome.failure_code.as_deref(),
        Some("invalid_request")
    );
    assert_eq!(refused_outcome.retryable, Some(false));
}

fn persist_runner_exchange_projection_for_test(
    db: &Path,
    registration: &crate::run_store::ledger::AttemptRegistration,
) -> anyhow::Result<i64> {
    let mut conn = rusqlite::Connection::open(db)?;
    let tx = conn.transaction()?;
    let record_id = crate::run_store::persist_runner_exchange_projection_tx(&tx, registration)?;
    tx.commit()?;
    Ok(record_id)
}

#[test]
fn runner_exchange_projection_requires_canonical_finalize_and_retries_idempotently() {
    let root = temp_root("ledger-projection");
    let db = root.join("runner-exchange.sqlite");
    let request = request(&root, "runner.sh");
    let registration = super::ledger_registration(&request).unwrap();
    crate::run_store::ledger::register_attempt(&db, &registration).unwrap();
    let result = super::failure_result(
        &request,
        ExchangeStatus::ExecutionError,
        "process_exit",
        "provider process exited".to_string(),
        serde_json::json!({"exit_code": 1}),
        super::FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: Some(1),
        },
    );
    assert!(
        persist_runner_exchange_projection_for_test(&db, &registration).is_err(),
        "the compatibility projection cannot precede canonical finalization"
    );
    super::finalize_and_project(&db, &root, &request, &result).unwrap();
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
    let stored_request: Value = serde_json::from_str(&request_json).unwrap();
    let stored_result: Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(stored_request, serde_json::to_value(&request).unwrap());
    assert_eq!(stored_result, serde_json::to_value(&result).unwrap());
    conn.execute(
        "UPDATE runner_exchange_records SET result_json = '{\"conflict\":true}'
         WHERE invocation_id = ?1 AND exchange_id = ?2",
        rusqlite::params![request.provenance.invocation_id, request.exchange_id],
    )
    .unwrap();
    let mut stdout = Vec::new();
    let mut finish_calls = 0;
    let projection_error = super::cli::finish_and_emit_to(
        &mut stdout,
        &request,
        result.clone(),
        &mut |request, result| {
            finish_calls += 1;
            super::finalize_and_project(&db, &root, request, result)
        },
    )
    .unwrap_err();
    let message = format!("{projection_error:#}");
    assert!(
        message.contains("conflicting Runner Exchange projection"),
        "projection failure must report its projection conflict: {message}"
    );
    assert_eq!(
        finish_calls, 2,
        "structured failure persistence is attempted"
    );
    assert!(
        stdout.is_empty(),
        "ledger write failures emit no result JSON"
    );
    let canonical =
        crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id).unwrap();
    assert_eq!(canonical.attempt.status, "failed");
    assert_eq!(canonical.attempt.outcome, "unknown");
    assert_eq!(
        canonical.attempt.failure_code.as_deref(),
        Some("process_exit")
    );

    let conflict = super::failure_result(
        &request,
        ExchangeStatus::ExecutionError,
        "different_failure",
        "different result".to_string(),
        serde_json::json!({}),
        super::FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: Some(2),
        },
    );
    assert!(
        super::finalize_and_project(&db, &root, &request, &conflict).is_err(),
        "a changed terminal envelope must not overwrite canonical data or its projection"
    );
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
fn runner_exchange_projection_failure_rolls_back_before_failure_retry() {
    let root = temp_root("ledger-projection-rollback");
    let db = root.join("runner-exchange.sqlite");
    let request = request(&root, "runner.sh");
    let registration = super::ledger_registration(&request).unwrap();
    crate::run_store::ledger::register_attempt(&db, &registration).unwrap();
    let result = super::failure_result(
        &request,
        ExchangeStatus::ExecutionError,
        "process_exit",
        "provider process exited".to_string(),
        serde_json::json!({"exit_code": 1}),
        super::FailureExecution {
            started_at: None,
            finished_at: None,
            exit_code: Some(1),
        },
    );
    let mut injected = true;
    let mut stdout = Vec::new();
    let error =
        super::cli::finish_and_emit_to(&mut stdout, &request, result, &mut |request, result| {
            let registration = super::ledger_registration(request)?;
            let outcome = super::ledger_outcome(result)?;
            crate::run_store::ledger::finalize_attempt_with(
                &db,
                &registration,
                &outcome,
                &root,
                |tx| {
                    crate::run_store::persist_runner_exchange_projection_tx(tx, &registration)?;
                    if injected {
                        injected = false;
                        Err(anyhow::anyhow!("injected projection callback failure"))
                    } else {
                        Ok(())
                    }
                },
            )?;
            Ok(())
        })
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("injected projection callback failure"),
        "{message}"
    );
    assert!(!injected);
    assert!(
        stdout.is_empty(),
        "ledger write failures emit no result JSON"
    );

    let canonical =
        crate::run_store::ledger::show_attempt(&db, &registration.identity.attempt_id).unwrap();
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
    let stored: serde_json::Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(stored["status"], "refused");
    assert_eq!(stored["error"]["code"], "ledger_persistence_failed");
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

    let mut conflict = outcome;
    conflict.failure_code = Some("different_failure".to_string());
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
