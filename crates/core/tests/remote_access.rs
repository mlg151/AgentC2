//! The store commits a mutation only after its write succeeds, so a failed
//! persist can never leave the running gateway accepting state the stored
//! file does not hold.

use serde_json::json;

use agentc2_core::remote_access::RemoteAccessStore;

#[test]
fn store_commits_only_after_the_write_succeeds() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("remote-access.json");
    std::fs::write(
        &path,
        json!({
            "enabled": false,
            "port": 43127,
            "url": "",
            "transport": "https",
            "devices": [{
                "id": "11111111-2222-4333-8444-555555555555",
                "name": "Phone",
                "secretHash": "0".repeat(64),
                "createdAt": "2026-01-01T00:00:00.000Z",
                "expiresAt": 4102444800000i64,
            }],
            "requests": [],
        })
        .to_string(),
    )
    .unwrap();
    let store = RemoteAccessStore::open(&path).unwrap();

    let status = store
        .configure(&json!({
            "enabled": true,
            "port": 43127,
            "url": "",
            "transport": "https",
        }))
        .unwrap();
    assert_eq!(status["enabled"], json!(true));

    // The stored path becomes a directory: every later write fails.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    // A failed configuration leaves the running gateway on the committed
    // configuration instead of running memory ahead of disk.
    let failed = store.configure(&json!({
        "enabled": false,
        "port": 43128,
        "url": "",
        "transport": "https",
    }));
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(store.status(false)["enabled"], json!(true));
    assert_eq!(store.access().port(), 43127);

    // A failed revocation keeps the device accepted.
    let failed = store.revoke("11111111-2222-4333-8444-555555555555");
    assert!(failed.is_err(), "{failed:?}");
    let status = store.status(false);
    assert_eq!(status["devices"].as_array().unwrap().len(), 1);
}
