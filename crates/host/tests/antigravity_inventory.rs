use std::{
    fs::{self, File, FileTimes},
    process::Command,
    time::{Duration, UNIX_EPOCH},
};

use agentc2_host::antigravity;
use serde_json::{Value, json};

#[test]
fn lists_both_layouts_without_loading_conversation_content() {
    let snapshot = tempfile::tempdir().unwrap();
    let current = snapshot.path().join("antigravity-cli/conversations");
    let legacy = snapshot.path().join("antigravity/conversations");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&legacy).unwrap();
    let shared = current.join("shared-id.db");
    let bytes = b"SQLite format 3\0opaque trajectory";
    fs::write(&shared, bytes).unwrap();
    File::options()
        .write(true)
        .open(&shared)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(1712345678999)))
        .unwrap();
    fs::write(current.join("legacy-id.db"), b"invalid").unwrap();
    fs::write(current.join("bad!.db"), bytes).unwrap();
    fs::write(current.join("short.db"), b"SQLite").unwrap();
    fs::create_dir(current.join("folder-id.db")).unwrap();
    File::create(legacy.join("shared-id.pb")).unwrap();
    File::create(legacy.join("legacy-id.pb")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&shared, current.join("linked-id.db")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .arg("antigravity")
        .arg(snapshot.path())
        .arg("sessions")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["id"], "legacy-id");
    assert_eq!(
        rows[1],
        json!({
            "key":"antigravity:shared-id", "provider":"antigravity", "id":"shared-id",
            "title":"Antigravity conversation shared-i", "cwd":"", "updatedAt":"2024-04-05T19:34:38Z",
            "state":"saved", "kind":"conversation", "canResume":true,
        })
    );
    assert_eq!(fs::read(shared).unwrap(), bytes);

    // The current layout wins over a legacy file with the same id, regardless
    // of which one the directory listing returns first.
    fs::write(legacy.join("shared-id.pb"), b"legacy copy").unwrap();
    let conflict = antigravity::sessions(snapshot.path()).unwrap();
    let conflict = conflict
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "shared-id")
        .collect::<Vec<_>>();
    assert_eq!(conflict.len(), 1, "{conflict:?}");
    assert_eq!(conflict[0]["updatedAt"], "2024-04-05T19:34:38Z");

    #[cfg(unix)]
    {
        let linked_root = snapshot.path().join("linked-root");
        std::os::unix::fs::symlink(snapshot.path(), &linked_root).unwrap();
        assert!(antigravity::sessions(&linked_root).is_err());
        let only_links = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            snapshot.path().join("antigravity-cli"),
            only_links.path().join("antigravity-cli"),
        )
        .unwrap();
        assert_eq!(antigravity::sessions(only_links.path()).unwrap(), json!([]));
    }
}
