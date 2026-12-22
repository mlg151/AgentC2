use agentc2_core::workspace_store::WorkspaceStore;

#[test]
fn fresh_files_request_onboarding_and_completion_persists() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    assert!(store.onboarding_required().unwrap());
    store.complete_onboarding().unwrap();
    assert!(!store.onboarding_required().unwrap());
    assert_eq!(store.document().unwrap()["onboardingComplete"], true);

    drop(store);
    let reopened = WorkspaceStore::open(&path).unwrap();
    assert!(!reopened.onboarding_required().unwrap());
}

#[test]
fn legacy_files_do_not_request_onboarding_and_settings_save_completes_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.json");
    std::fs::write(
        &path,
        include_bytes!("../../../tests/fixtures/workspace-v1.json"),
    )
    .unwrap();
    let store = WorkspaceStore::open(&path).unwrap();
    assert!(!store.onboarding_required().unwrap());

    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_path = fresh_dir.path().join("workspace.json");
    let fresh = WorkspaceStore::open(&fresh_path).unwrap();
    let settings = fresh.document().unwrap()["settings"].clone();
    fresh.save_settings(&settings).unwrap();
    assert!(!fresh.onboarding_required().unwrap());
    assert_eq!(fresh.document().unwrap()["onboardingComplete"], true);
}
