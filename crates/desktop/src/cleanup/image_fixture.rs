use super::*;

#[test]
fn clipboard_helper_validates_and_writes_a_private_png_only_in_fixture_home() {
    use agentc2_host::chat_remote::run;
    use std::{fs, os::unix::fs::PermissionsExt};
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch.path();
    let send = |png: &str| {
        let local = image_invocation(None, png.into()).unwrap();
        let ssh = image_invocation(
            Some(("disposable@example.invalid".into(), 2222)),
            png.into(),
        )
        .unwrap();
        for invocation in [&local, &ssh] {
            assert_eq!(invocation.stdin, png.as_bytes());
            if png.len() > 20 {
                assert!(!invocation.args.iter().any(|arg| arg.contains(png)));
            }
        }
        run(
            &local,
            Duration::from_secs(5),
            "fixture upload",
            |command| {
                command.env("HOME", home);
            },
        )
    };
    assert!(send("invalid").is_err());
    assert!(!home.join(".cache").exists());
    let parent = home.join(".cache/agent-hq");
    fs::create_dir_all(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    let result = send(png).unwrap();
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
        fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::read(path).unwrap().len(),
        result["bytes"].as_u64().unwrap() as usize
    );
}
