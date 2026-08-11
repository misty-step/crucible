use super::*;

#[test]
fn default_db_path_resolves_env_set_unset_and_empty_in_precedence_order() {
    let _guard = CRUCIBLE_DB_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
    unsafe {
        std::env::remove_var("CRUCIBLE_DB");
    }
    assert_eq!(
        default_db_path(),
        PathBuf::from(DEFAULT_DB_PATH),
        "unset CRUCIBLE_DB falls back to the compiled-in default"
    );

    // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
    unsafe {
        std::env::set_var("CRUCIBLE_DB", "");
    }
    assert_eq!(
        default_db_path(),
        PathBuf::from(DEFAULT_DB_PATH),
        "an empty CRUCIBLE_DB is treated as unset, not a literal empty path"
    );

    // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
    unsafe {
        std::env::set_var("CRUCIBLE_DB", "/tmp/ff-s1-proof.sqlite");
    }
    assert_eq!(
        default_db_path(),
        PathBuf::from("/tmp/ff-s1-proof.sqlite"),
        "a set, non-empty CRUCIBLE_DB wins over the compiled-in default"
    );

    // SAFETY: serialized by CRUCIBLE_DB_ENV_LOCK above.
    unsafe {
        std::env::remove_var("CRUCIBLE_DB");
    }
}

/// Runs `git <args>` in `dir` with `GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM`
/// pointed at `/dev/null` for every call (not just `init`) -- so this test
/// never reads, and cannot hang on, the operator's real global git config
/// (e.g. `commit.gpgsign = true` waiting on a passphrase).
fn run_git_in(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} in {} failed", dir.display());
}

/// A throwaway git checkout with one commit and a per-test local
/// identity, isolated from the operator's real git config (see
/// `run_git_in`).
fn init_scratch_git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create scratch repo dir");
    run_git_in(dir, &["init", "--quiet"]);
    for (key, value) in [
        ("user.email", "ff-s1@example.test"),
        ("user.name", "ff-s1 test"),
    ] {
        run_git_in(dir, &["config", key, value]);
    }
    std::fs::write(dir.join("README.md"), "scratch fixture repo\n").expect("write readme");
    run_git_in(dir, &["add", "README.md"]);
    run_git_in(dir, &["commit", "--quiet", "-m", "initial commit"]);
}

fn git_head_sha(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git rev-parse HEAD");
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .expect("git sha is utf8")
        .trim()
        .to_string()
}

#[test]
fn git_provenance_resolves_sha_and_repo_inside_a_git_checkout() {
    let root = temp_dir("git-provenance-inside");
    init_scratch_git_repo(&root);
    let expected_sha = git_head_sha(&root);
    let expected_repo = root
        .file_name()
        .expect("scratch repo dir has a name")
        .to_string_lossy()
        .into_owned();

    let spec_path = root.join("spec.json").display().to_string();
    let (git_sha, repo) = git_provenance(Some(spec_path.as_str()));
    assert_eq!(git_sha, Some(expected_sha));
    assert_eq!(repo, Some(expected_repo));
}

#[test]
fn git_provenance_uses_origin_name_across_worktree_directories() {
    let root = temp_dir("git-provenance-origin");
    init_scratch_git_repo(&root);
    run_git_in(
        &root,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:misty-step/crucible.git",
        ],
    );
    let spec_path = root.join("spec.json").display().to_string();

    let (_, repo) = git_provenance(Some(spec_path.as_str()));
    assert_eq!(repo.as_deref(), Some("crucible"));
}

#[test]
fn git_provenance_is_null_outside_a_git_checkout_and_for_no_spec_path() {
    let root = temp_dir("git-provenance-outside");
    // Deliberately NOT a git repo -- system temp dirs never are.
    let spec_path = root.join("spec.json").display().to_string();
    assert_eq!(git_provenance(Some(spec_path.as_str())), (None, None));
    assert_eq!(
        git_provenance(None),
        (None, None),
        "a built-in receipt run has no spec path at all"
    );
}

/// An integration-shaped test at this layer: persists a real run whose
/// spec lives inside a fresh git checkout, and asserts the stored run
/// carries that checkout's HEAD sha and repo name end to end through
/// `persist_report` -> `show_run`/`list_runs` -- not just the isolated
/// `git_provenance` helper above.
#[test]
fn persisted_run_carries_git_provenance_from_the_spec_directory() {
    let root = temp_dir("git-provenance-persist");
    init_scratch_git_repo(&root);
    let expected_sha = git_head_sha(&root);
    let expected_repo = root
        .file_name()
        .expect("scratch repo dir has a name")
        .to_string_lossy()
        .into_owned();

    let report = prompt_report(&root, "test/model-a", true);
    let db = root.join("runs.sqlite");
    persist_report(&db, &report).expect("persist report from inside a git checkout");

    let list = list_runs(&db, RunListFilter::default()).expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].git_sha, Some(expected_sha.clone()));
    assert_eq!(list.runs[0].repo, Some(expected_repo.clone()));

    let run_id = list.runs[0].run_id.clone();
    let detail = show_run(&db, &run_id).expect("show run");
    assert_eq!(detail.run.git_sha, Some(expected_sha));
    assert_eq!(detail.run.repo, Some(expected_repo));
}

/// Sibling case: a spec outside any git checkout persists fine and
/// carries null provenance rather than failing or warning the run.
#[test]
fn persisted_run_carries_null_provenance_outside_a_git_checkout() {
    let root = temp_dir("git-provenance-persist-outside");
    let report = prompt_report(&root, "test/model-a", true);
    let db = root.join("runs.sqlite");
    persist_report(&db, &report).expect("persist report outside a git checkout");

    let list = list_runs(&db, RunListFilter::default()).expect("list runs");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].git_sha, None);
    assert_eq!(list.runs[0].repo, None);
}

/// A ledger created by code that predates `git_sha`/`repo` (this crate's
/// full additive-migration history up to but not including this ticket)
/// must still open, and its pre-existing rows must read back with `NULL`
/// provenance rather than failing -- the same guarantee every earlier
/// `ensure_column` addition (harness, trusted, response_model, ...) already
/// carries.
#[test]
fn opening_a_ledger_that_predates_git_provenance_backfills_null_columns() {
    let root = temp_dir("git-provenance-migration");
    let db = root.join("runs.sqlite");

    {
        // Only the ORIGINAL base tables -- no harness/tool_allowlist/
        // trusted/response_model/scoring_id/resource_envelope/git_sha/repo
        // at all -- so reopening exercises the full additive-migration
        // mechanism, not just the two newest columns.
        let conn = Connection::open(&db).expect("open pre-migration db");
        conn.execute_batch(
                "CREATE TABLE invocations (
                    invocation_id TEXT PRIMARY KEY,
                    created_at_unix_ms INTEGER NOT NULL,
                    output_dir TEXT NOT NULL,
                    run_report_path TEXT NOT NULL,
                    report_schema_version TEXT NOT NULL,
                    report_json TEXT NOT NULL
                );
                CREATE TABLE run_records (
                    run_id TEXT PRIMARY KEY,
                    invocation_id TEXT NOT NULL REFERENCES invocations(invocation_id) ON DELETE CASCADE,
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
                    eval_json TEXT NOT NULL
                );",
            )
            .expect("create pre-migration invocations/run_records tables");

        conn.execute(
                "INSERT INTO invocations (
                    invocation_id, created_at_unix_ms, output_dir, run_report_path,
                    report_schema_version, report_json
                ) VALUES ('inv-pre', 0, 'out', 'out/run-report.json', 'crucible.run_report.v1', '{}')",
                [],
            )
            .expect("seed pre-migration invocation");
        conn.execute(
            "INSERT INTO run_records (
                    run_id, invocation_id, ordinal, benchmark_id, title, runner_kind,
                    config_id, provider, model, created_at_unix_ms, output_dir,
                    run_report_path, evidence_path, spec_path, score_metric, successes,
                    n, point, lower, upper, confidence, score_method, eval_json
                ) VALUES (
                    'inv-pre:pre-migration', 'inv-pre', 0, 'pre-migration-bench', 'Pre-migration',
                    'key_recall', 'probe', NULL, NULL, 0, 'out',
                    'out/run-report.json', NULL, NULL, 'pr_review_key_recall', 1,
                    1, 1.0, 0.0, 1.0, 0.95, 'Wilson', '{}'
                )",
            [],
        )
        .expect("seed pre-migration run record");
    }

    let list = list_runs(&db, RunListFilter::default())
        .expect("list runs on a ledger that predates git provenance");
    assert_eq!(list.runs.len(), 1);
    assert_eq!(list.runs[0].benchmark_id, "pre-migration-bench");
    assert_eq!(list.runs[0].git_sha, None);
    assert_eq!(list.runs[0].repo, None);

    let detail = show_run(&db, "inv-pre:pre-migration")
        .expect("show a pre-migration run after reopening the ledger");
    assert_eq!(detail.run.git_sha, None);
    assert_eq!(detail.run.repo, None);
    let conn = Connection::open(&db).expect("reopen migrated ledger");
    let exchange_table: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'runner_exchange_records'",
            [],
            |row| row.get(0),
        )
        .expect("query runner exchange migration");
    assert_eq!(exchange_table, 1);
}

#[test]
fn db_write_path_inside_checkout_must_stay_under_runs() {
    let err = validate_db_write_path(Path::new("crucible-runs.sqlite"))
        .expect_err("repo-local DB outside runs is rejected");
    assert!(
        err.to_string().contains("runs/"),
        "error points callers at the gitignored runs tree: {err}"
    );
    let cwd = std::env::current_dir().expect("current dir");
    validate_db_write_path(&cwd.join("tracked.sqlite"))
        .expect_err("absolute repo-local DB outside runs is rejected");
    validate_db_write_path(Path::new("runs/local/crucible-runs.sqlite"))
        .expect("repo-local DB under runs is allowed");
}
