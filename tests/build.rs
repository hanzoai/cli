//! Verify container builds route strictly through Hanzo Factory `/v1/build`
//! runner VMs and never spawn local BuildKit/buildctl microVMs.

use assert_cmd::Command;

#[test]
fn container_build_requires_tag_and_routes_to_factory_v1_build() {
    let dir = tempfile::tempdir().unwrap();
    let assert = Command::cargo_bin("hanzo")
        .unwrap()
        .args(["cloud", "build"])
        .arg(dir.path())
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("POST /v1/build"),
        "expected Factory /v1/build guidance, got: {stderr}"
    );
    assert!(
        !stderr.to_ascii_lowercase().contains("buildkit")
            && !stderr.to_ascii_lowercase().contains("buildctl"),
        "BuildKit must never appear in container build path: {stderr}"
    );
}
