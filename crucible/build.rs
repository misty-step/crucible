use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(manifest_dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn valid_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn main() {
    println!("cargo:rerun-if-env-changed=CRUCIBLE_GIT_COMMIT");
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let commit = env::var("CRUCIBLE_GIT_COMMIT")
        .ok()
        .or_else(|| git(&manifest_dir, &["rev-parse", "HEAD"]))
        .filter(|value| valid_commit(value))
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=CRUCIBLE_GIT_COMMIT={commit}");
    let reference =
        git(&manifest_dir, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_else(|| "HEAD".to_string());
    if let Some(path) = git(&manifest_dir, &["rev-parse", "--git-path", &reference]) {
        println!("cargo:rerun-if-changed={path}");
    }
}
