use super::*;
fn harbor_task_specs(ids: &[&str]) -> Vec<HarborTaskSpec> {
    ids.iter()
        .map(|id| HarborTaskSpec {
            task_id: (*id).to_string(),
            task_dir: format!("tasks/{id}"),
        })
        .collect()
}

#[test]
fn harbor_task_selector_filters_in_declared_order_and_empty_means_all() {
    let tasks = harbor_task_specs(&["task-a", "task-b", "task-c"]);
    let selected = select_harbor_tasks(&tasks, &["task-c".into(), "task-a".into()])
        .expect("known task selectors");
    assert_eq!(
        selected
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<Vec<_>>(),
        vec!["task-a", "task-c"]
    );
    let all = select_harbor_tasks(&tasks, &[]).expect("empty selector runs all tasks");
    assert_eq!(all.len(), tasks.len());
}

#[test]
fn harbor_task_selector_rejects_unknown_ids() {
    let tasks = harbor_task_specs(&["task-a", "task-b"]);
    let err = select_harbor_tasks(&tasks, &["missing".into()]).unwrap_err();
    assert!(err.to_string().contains("unknown Harbor task ID(s)"));
    assert!(err.to_string().contains("missing"));
}

#[test]
fn harbor_task_selector_rejects_duplicate_ids() {
    let tasks = harbor_task_specs(&["task-a", "task-b"]);
    let err = select_harbor_tasks(&tasks, &["task-a".into(), "task-a".into()]).unwrap_err();
    assert!(err.to_string().contains("duplicate --task selector"));
}

#[test]
fn harbor_task_selector_rejects_duplicate_declared_ids_before_selection() {
    let tasks = harbor_task_specs(&["task-a", "task-a", "task-b"]);
    for requested in [Vec::new(), vec!["task-b".to_string()]] {
        let err = select_harbor_tasks(&tasks, &requested).unwrap_err();
        assert!(err.to_string().contains("duplicate Harbor task ID"));
        assert!(err.to_string().contains("task-a"));
    }
}

#[test]
fn harbor_task_selector_rejects_non_harbor_runners_before_dispatch() {
    let spec = minimal_spec(None, "key-recall");
    let runner = RunnerSpec {
        kind: RunnerKind::KeyRecall,
        corpus: CorpusSpec::DaedalusTrials {
            arena_dir: "arena".to_string(),
            trials_jsonl: "trials.jsonl".to_string(),
            candidate_id: "candidate".to_string(),
            tasks: Vec::new(),
        },
    };
    let err = run_runner_with_harbor_tasks(
        &crate::run_store::default_db_path(),
        &spec,
        &runner,
        Path::new("spec.json"),
        Path::new("out"),
        &RunOptions::default(),
        &["task-a".to_string()],
    )
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("--task is supported only with a harbor_task runner"));
}

#[test]
fn harbor_mount_preflight_accepts_task_and_output_paths_under_home() {
    let home = std::env::var("HOME").expect("HOME must be set to run this test");
    let under_home = Path::new(&home).join("crucible-harbor-test-marker-that-need-not-exist");
    assert!(require_harbor_mount_under_home("task_dir", &under_home).is_ok());
    assert!(require_harbor_mount_under_home("job output directory", &under_home).is_ok());
}

#[test]
fn harbor_mount_preflight_refuses_task_and_output_paths_outside_home() {
    for kind in ["task_dir", "job output directory"] {
        let err =
            require_harbor_mount_under_home(kind, Path::new("/etc/definitely-not-under-home"))
                .unwrap_err();
        assert!(err.to_string().contains(kind));
        assert!(err.to_string().contains("outside $HOME"));
        assert!(err.to_string().contains("RewardFileNotFoundError"));
    }
}

#[test]
fn harbor_runner_refuses_an_outside_home_output_before_cli_preflight() {
    let mut spec = minimal_spec(None, "harbor-mount-preflight");
    spec.graders = crucible_core::GraderManifest {
        graders: vec![crucible_core::Grader {
            id: "harbor_verifier".to_string(),
            kind: GraderKind::Deterministic,
        }],
    };
    let runner = RunnerSpec {
        kind: RunnerKind::HarborTask,
        corpus: CorpusSpec::HarborTasks {
            config: HarborRunConfig {
                agent: "oracle".to_string(),
                agent_import_path: None,
                model: None,
                job_timeout_ms: None,
                resource_envelope: None,
                agent_kwargs: BTreeMap::new(),
                agent_allowed_hosts: Vec::new(),
            },
            tasks: vec![HarborTaskSpec {
                task_id: "never-reached".to_string(),
                task_dir: "also-never-reached".to_string(),
            }],
        },
    };

    let err = run_harbor_task(
        &spec,
        &runner,
        Path::new("/etc/spec-is-not-read.json"),
        Path::new("/etc/crucible-harbor-output-is-not-created"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("job output directory"));
    assert!(err.to_string().contains("outside $HOME"));
    assert!(err.to_string().contains("RewardFileNotFoundError"));
}

#[test]
fn harbor_command_uses_exactly_one_named_agent_flag() {
    let config = HarborRunConfig {
        agent: "oracle".to_string(),
        agent_import_path: None,
        model: Some("openai/gpt-4o".to_string()),
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::new(),
        agent_allowed_hosts: Vec::new(),
    };
    let command = build_harbor_command(
        &config,
        Path::new("/tmp/task"),
        Path::new("/tmp/jobs/task"),
        None,
    )
    .unwrap();
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "run",
            "-p",
            "/tmp/task",
            "-a",
            "oracle",
            "-o",
            "/tmp/jobs/task",
            "--job-name",
            "run",
            "-y",
            "-k",
            "1",
            "-n",
            "1",
            "--max-retries",
            "0",
            "-m",
            "openai/gpt-4o",
        ]
    );
    assert!(
        command
            .get_args()
            .all(|arg| arg != std::ffi::OsStr::new("--agent-import-path")),
        "named Harbor runs must not receive a custom import flag"
    );
    assert!(
        command
            .get_envs()
            .all(|(key, _)| key != std::ffi::OsStr::new("PYTHONPATH")),
        "named Harbor runs must not rewrite PYTHONPATH"
    );
    for forbidden in [
        "OPENROUTER_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
        "DOCKER_CONFIG",
        "PYTHONPATH",
    ] {
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != std::ffi::OsStr::new(forbidden)),
            "named Harbor runs must omit {forbidden}"
        );
    }
    assert!(
        command.get_envs().all(|(key, _)| {
            HARBOR_SAFE_ENV_KEYS
                .iter()
                .any(|allowed| key == std::ffi::OsStr::new(allowed))
        }),
        "named Harbor runs must use only the safe runtime environment"
    );
    assert_eq!(
        command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("PATH"))
            .and_then(|(_, value)| value),
        std::env::var_os("PATH").as_deref(),
        "Harbor command must retain PATH for command lookup"
    );
}

#[test]
fn harbor_command_uses_custom_agent_and_spec_directory_pythonpath() {
    let config = HarborRunConfig {
        agent: "omp-local-label".to_string(),
        agent_import_path: Some("omp_harbor_agent:OmpLocal".to_string()),
        model: None,
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::new(),
        agent_allowed_hosts: Vec::new(),
    };
    let spec_dir = Path::new("/tmp/eval-spec");
    let command = build_harbor_command(
        &config,
        Path::new("/tmp/task"),
        Path::new("/tmp/jobs/task"),
        Some(spec_dir),
    )
    .unwrap();
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "run",
            "-p",
            "/tmp/task",
            "--agent-import-path",
            "omp_harbor_agent:OmpLocal",
            "-o",
            "/tmp/jobs/task",
            "--job-name",
            "run",
            "-y",
            "-k",
            "1",
            "-n",
            "1",
            "--max-retries",
            "0",
        ]
    );
    assert!(
        command
            .get_args()
            .all(|arg| arg != std::ffi::OsStr::new("-a")),
        "custom Harbor runs must not receive the named agent flag"
    );
    let pythonpath = command
        .get_envs()
        .find(|(key, _)| key.to_string_lossy() == "PYTHONPATH")
        .and_then(|(_, value)| value)
        .expect("custom Harbor runs set child-only PYTHONPATH");
    let paths: Vec<PathBuf> = std::env::split_paths(pythonpath).collect();
    assert_eq!(
        paths,
        vec![
            spec_dir.to_path_buf(),
            spec_dir.parent().unwrap().to_path_buf()
        ]
    );
    for forbidden in [
        "OPENROUTER_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
        "DOCKER_CONFIG",
    ] {
        assert!(
            command
                .get_envs()
                .all(|(key, _)| key != std::ffi::OsStr::new(forbidden)),
            "custom Harbor runs must omit {forbidden}"
        );
    }
    assert!(
        command.get_envs().all(|(key, _)| {
            key == std::ffi::OsStr::new("PYTHONPATH")
                || HARBOR_SAFE_ENV_KEYS
                    .iter()
                    .any(|allowed| key == std::ffi::OsStr::new(allowed))
        }),
        "custom Harbor runs must use only safe runtime keys plus staged PYTHONPATH"
    );
}

#[test]
fn harbor_command_sorts_kwargs_and_forces_agent_host_controls() {
    let config = HarborRunConfig {
        agent: "omp".to_string(),
        agent_import_path: None,
        model: None,
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::from([
            ("thinking".to_string(), "high".to_string()),
            ("composition".to_string(), "controlled_raw".to_string()),
        ]),
        agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
    };
    let command = build_harbor_command(
        &config,
        Path::new("/tmp/task"),
        Path::new("/tmp/jobs/task"),
        None,
    )
    .unwrap();
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "run",
            "-p",
            "/tmp/task",
            "-a",
            "omp",
            "-o",
            "/tmp/jobs/task",
            "--job-name",
            "run",
            "-y",
            "-k",
            "1",
            "-n",
            "1",
            "--max-retries",
            "0",
            "--agent-kwarg",
            "composition=controlled_raw",
            "--agent-kwarg",
            "thinking=high",
            "--allow-agent-host",
            "mint.tail5f5eb4.ts.net",
        ]
    );
}

#[test]
fn harbor_identity_changes_when_agent_kwargs_change() {
    let base = HarborRunConfig {
        agent: "omp".to_string(),
        agent_import_path: None,
        model: Some("openrouter/openai/example".to_string()),
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::from([
            ("composition".to_string(), "controlled_raw".to_string()),
            ("thinking".to_string(), "high".to_string()),
        ]),
        agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
    };
    let mut changed = base.clone();
    changed
        .agent_kwargs
        .insert("thinking".to_string(), "low".to_string());

    let first = super::harbor_identity(&base).expect("base identity");
    let second = super::harbor_identity(&changed).expect("changed identity");
    assert_ne!(first.agent_kwargs_digest, second.agent_kwargs_digest);
    assert_ne!(first.reasoning_effort, second.reasoning_effort);
}

#[test]
fn harbor_identity_changes_when_allowed_hosts_change() {
    let base = HarborRunConfig {
        agent: "omp".to_string(),
        agent_import_path: None,
        model: None,
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::from([("composition".to_string(), "native_default".to_string())]),
        agent_allowed_hosts: vec!["mint.tail5f5eb4.ts.net".to_string()],
    };
    let mut changed = base.clone();
    changed
        .agent_allowed_hosts
        .push("api.example.test".to_string());
    changed.agent_allowed_hosts.sort();

    let first = super::harbor_identity(&base).expect("base identity");
    let second = super::harbor_identity(&changed).expect("changed identity");
    assert_ne!(
        first.agent_allowed_hosts_digest,
        second.agent_allowed_hosts_digest
    );
    assert_eq!(first.network_authority, "agent_allowlist");
    assert_eq!(second.network_authority, "agent_allowlist");
}

#[test]
fn harbor_command_validates_owned_agent_kwargs_syntax() {
    let config = HarborRunConfig {
        agent: "omp".to_string(),
        agent_import_path: None,
        model: None,
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::from([("task".to_string(), "value".to_string())]),
        agent_allowed_hosts: Vec::new(),
    };
    assert!(build_harbor_command(
        &config,
        Path::new("/tmp/task"),
        Path::new("/tmp/jobs"),
        None
    )
    .is_ok());
    for (key, value) in [
        ("bad key", "value"),
        ("thinking", "high value"),
        ("thinking", "high=value"),
    ] {
        let config = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::from([(key.to_string(), value.to_string())]),
            agent_allowed_hosts: Vec::new(),
        };
        assert!(build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs"),
            None
        )
        .is_err());
    }
}

#[test]
fn harbor_command_rejects_unsafe_or_unsorted_agent_hosts() {
    for hosts in [
        vec!["localhost".to_string()],
        vec!["127.0.0.1".to_string()],
        vec!["https://mint.tail5f5eb4.ts.net".to_string()],
        vec!["*.example.com".to_string()],
        vec!["mint.tail5f5eb4.ts.net:443".to_string()],
        vec!["z.example.com".to_string(), "a.example.com".to_string()],
        vec!["a.example.com".to_string(), "a.example.com".to_string()],
    ] {
        let config = HarborRunConfig {
            agent: "omp".to_string(),
            agent_import_path: None,
            model: None,
            job_timeout_ms: None,
            resource_envelope: None,
            agent_kwargs: BTreeMap::new(),
            agent_allowed_hosts: hosts,
        };
        assert!(build_harbor_command(
            &config,
            Path::new("/tmp/task"),
            Path::new("/tmp/jobs"),
            None
        )
        .is_err());
    }
}

#[test]
fn harbor_command_rejects_blank_custom_agent_import_before_spawn() {
    let config = HarborRunConfig {
        agent: "omp-local-label".to_string(),
        agent_import_path: Some("   ".to_string()),
        model: None,
        job_timeout_ms: None,
        resource_envelope: None,
        agent_kwargs: BTreeMap::new(),
        agent_allowed_hosts: Vec::new(),
    };
    let err = build_harbor_command(
        &config,
        Path::new("/tmp/task"),
        Path::new("/tmp/jobs/task"),
        Some(Path::new("/tmp/eval-spec")),
    )
    .expect_err("blank custom import paths must fail before spawn");
    assert!(err.to_string().contains("agent_import_path"));
    assert!(err.to_string().contains("blank"));
}

#[test]
fn read_harbor_trial_result_reads_the_single_trial_subdirectory() {
    let dir = unique_temp_dir("crucible-harbor-trial-test").expect("temp dir");
    let trial_dir = dir.join("crucible-smoke__abc123");
    std::fs::create_dir_all(&trial_dir).unwrap();
    std::fs::write(
        trial_dir.join("result.json"),
        serde_json::json!({"task_name": "misty-step/crucible-smoke"}).to_string(),
    )
    .unwrap();

    let result = read_harbor_trial_result(&dir).unwrap();
    assert_eq!(result.trial_dir, trial_dir);
    assert_eq!(
        result
            .result_json
            .get("task_name")
            .and_then(serde_json::Value::as_str),
        Some("misty-step/crucible-smoke")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_harbor_trial_result_refuses_when_no_trial_subdirectory_exists() {
    let dir = unique_temp_dir("crucible-harbor-empty-job-test").expect("temp dir");
    let err = read_harbor_trial_result(&dir).unwrap_err();
    assert!(err.to_string().contains("no trial subdirectory"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_harbor_trial_result_refuses_when_multiple_trial_subdirectories_exist() {
    let dir = unique_temp_dir("crucible-harbor-multi-trial-test").expect("temp dir");
    for name in ["trial-a", "trial-b"] {
        let trial_dir = dir.join(name);
        std::fs::create_dir_all(&trial_dir).unwrap();
        std::fs::write(trial_dir.join("result.json"), "{}").unwrap();
    }
    let err = read_harbor_trial_result(&dir).unwrap_err();
    assert!(err.to_string().contains("exactly one trial subdirectory"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- trial isolation (docs/AGENTS.md "Trial isolation", crucible-975) ----
//
// These are the gate-level leakage probes the isolation contract
// requires: they run against the REAL `prepare_harbor_job_dir` /
// `harbor_job_dir` production code paths `run_one_harbor_task` uses, not
// a parallel test-only implementation, and need no live `harbor`/Docker
// install (that's why `read_harbor_trial_result_*` above and these tests
// never spawn the `harbor` CLI: this file's existing pattern is to prove
// the directory/parsing contract Crucible itself owns without depending
// on the external tool CI does not install).

#[test]
fn harbor_job_directory_clears_prior_trial_artifacts_before_reuse() {
    let jobs_root = unique_temp_dir("crucible-harbor-isolation-reuse").expect("temp dir");

    let job_dir = prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare job dir");
    std::fs::create_dir_all(&job_dir).unwrap();
    let leaked_marker = job_dir.join("prior-trial-secret.txt");
    std::fs::write(&leaked_marker, "leaked-from-prior-trial").unwrap();
    assert!(
        leaked_marker.exists(),
        "sanity: the simulated prior-trial artifact was actually written"
    );

    // The probe: prepare the SAME task id's job directory again, as a
    // second trial would. If isolation ever regressed (e.g. the clearing
    // step were removed), the leaked marker from the "prior trial" above
    // would still be readable here — this assertion is the leakage
    // probe, and it fails on any cross-trial visibility.
    let job_dir_again =
        prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare job dir again");
    assert_eq!(job_dir_again, job_dir, "same task id reuses the same slot");
    assert!(
        !leaked_marker.exists(),
        "a prior trial's artifact must not be visible to the next trial reusing this slot"
    );
    assert!(
        !job_dir_again.exists() || std::fs::read_dir(&job_dir_again).unwrap().next().is_none(),
        "the prepared job directory is either absent or empty, never pre-populated"
    );

    let _ = std::fs::remove_dir_all(&jobs_root);
}

#[test]
fn harbor_job_directories_are_disjoint_across_task_ids() {
    let jobs_root = unique_temp_dir("crucible-harbor-isolation-disjoint").expect("temp dir");

    let job_dir_a = prepare_harbor_job_dir(&jobs_root, "task-a").expect("prepare task-a");
    std::fs::create_dir_all(&job_dir_a).unwrap();
    let secret_a = job_dir_a.join("task-a-secret.txt");
    std::fs::write(&secret_a, "belongs to task-a only").unwrap();

    // The probe: a DIFFERENT task id's job directory must not contain, or
    // resolve to any path under, task-a's directory — a sibling trial
    // must have no way to see task-a's artifact through Crucible's own
    // directory layout.
    let job_dir_b = prepare_harbor_job_dir(&jobs_root, "task-b").expect("prepare task-b");
    assert_ne!(job_dir_a, job_dir_b, "distinct task ids get distinct slots");
    assert!(
            !job_dir_b.starts_with(&job_dir_a) && !job_dir_a.starts_with(&job_dir_b),
            "task-b's directory must not nest inside (or contain) task-a's: {job_dir_a:?} vs {job_dir_b:?}"
        );
    assert!(
        secret_a.exists(),
        "preparing a sibling task's job dir must not touch an unrelated task's artifacts"
    );
    assert!(
        std::fs::read_dir(&job_dir_b)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "task-b's freshly prepared directory contains none of task-a's files"
    );

    let _ = std::fs::remove_dir_all(&jobs_root);
}

#[test]
fn harbor_job_directory_rejects_path_escape_ids_before_creation() {
    let jobs_root = unique_temp_dir("crucible-harbor-task-id-paths").expect("temp dir");
    for task_id in [
        "",
        ".",
        "..",
        "../escape",
        "nested/task",
        "/absolute",
        r"..\escape",
        r"C:\escape",
        "C:escape",
    ] {
        let err = prepare_harbor_job_dir(&jobs_root, task_id).unwrap_err();
        assert!(
            err.to_string()
                .contains("one non-empty normal path component"),
            "unexpected error for task id {task_id:?}: {err}"
        );
        assert!(
            std::fs::read_dir(&jobs_root)
                .expect("read jobs root")
                .next()
                .is_none(),
            "invalid task id {task_id:?} created a job directory"
        );
    }
    let _ = std::fs::remove_dir_all(&jobs_root);
}
