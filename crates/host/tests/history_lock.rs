//! The host history lock: the deployed `cleanup_lock` semantics a Rust
//! launch takes — exclusive, non-blocking, and released on drop.

#![cfg(target_os = "linux")]

use agentc2_host::history_lock;

#[test]
fn the_host_lock_is_exclusive_and_released_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let first = history_lock::acquire_local(dir.path()).unwrap();
    // A second holder on the same home gets the deployed busy message, not
    // a hang.
    let error = history_lock::acquire_local(dir.path()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Another AgentC2 launch or history operation is running; retry after it finishes"
    );
    drop(first);
    // Dropping the holder releases the lock for the next launch.
    let second = history_lock::acquire_local(dir.path()).unwrap();
    drop(second);
}

#[test]
fn a_hard_linked_lock_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join(".agentc2-history.lock");
    std::fs::write(&lock, b"").unwrap();
    std::fs::hard_link(&lock, dir.path().join("other")).unwrap();
    let error = history_lock::acquire_local(dir.path()).unwrap_err();
    assert_eq!(error.to_string(), "Shared cleanup lock is unsupported");
}
