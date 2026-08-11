use super::*;
use crate::runner_exchange::tests::{temp_root, ENV_LOCK};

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
