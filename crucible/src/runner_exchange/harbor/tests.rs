use super::*;
use crate::runner_exchange::tests::temp_root;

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
        super::observed_harbor_reasoning_effort(Some("observed"), Some("resolved")),
        Some("observed".to_string())
    );
}

#[test]
fn harbor_observed_effort_falls_back_only_to_resolved_effort() {
    assert_eq!(
        super::observed_harbor_reasoning_effort(None, Some("resolved")),
        Some("resolved".to_string())
    );
    assert_eq!(super::observed_harbor_reasoning_effort(None, None), None);
}
