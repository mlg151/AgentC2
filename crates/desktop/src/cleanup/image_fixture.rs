use super::*;

#[test]
fn clipboard_helper_validates_and_writes_a_private_png_only_in_fixture_home() {
    use agentc2_host::chat_remote::{local_invocation, run};
    use std::{fs, os::unix::fs::PermissionsExt};
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path();
    let source = image_upload_source();
    let send = |png: &str| {
        run(
            &local_invocation(&json!({"png": png}), &source),
            Duration::from_secs(5),
            "fixture upload",
            |command| {
                command.env("HOME", home);
            },
        )
    };
    assert!(send("invalid").is_err());
    assert!(!home.join(".cache").exists());
    let result = send("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==").unwrap();
    let path = std::path::Path::new(result["path"].as_str().unwrap());
    let directory = home.join(".cache/agent-hq/uploads");
    assert_eq!(path.parent(), Some(directory.as_path()));
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::read(path).unwrap().len(),
        result["bytes"].as_u64().unwrap() as usize
    );
}
