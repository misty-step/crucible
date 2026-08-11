use super::*;
use crate::runner_exchange::tests::{clean_environment, temp_root, ENV_LOCK};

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
