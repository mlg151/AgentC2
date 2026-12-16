use agentc2_core::workspace_snapshot::{
    WorkspaceSnapshot, export_notes, export_pin, export_project,
};
use serde_json::{Value, from_slice, json, to_value, to_vec};

const DEPLOYED: &[u8] = include_bytes!("../../../tests/fixtures/workspace-v1.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/workspace-v1-expected.json");

#[test]
fn matches_the_deployed_local_projection_without_rewriting_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("workspace.json");
    std::fs::write(&path, DEPLOYED).unwrap();
    let snapshot = WorkspaceSnapshot::load(&path).unwrap();
    assert_eq!(
        to_value(snapshot).unwrap(),
        from_slice::<Value>(EXPECTED).unwrap()
    );
    assert_eq!(std::fs::read(path).unwrap(), DEPLOYED);
}

#[test]
fn treats_cached_capabilities_as_stale_and_does_not_restore_deleted_units() {
    let mut file: Value = from_slice(DEPLOYED).unwrap();
    let mut expected: Value = from_slice(EXPECTED).unwrap();
    let deleted = "primary/tmux:hq-012345abcdef";
    file["deletedSessions"]
        .as_array_mut()
        .unwrap()
        .push(deleted.into());
    file["workspace"]["situation"] = json!({"version":1,"anchorKey":null,"targetKey":"local/tmux:plain-terminal","focusedPane":"anchor"});
    expected["tabs"] = json!(["local/tmux:plain-terminal"]);
    expected["metadata"] = json!({});
    expected["hosts"][0]["units"] = json!([]);
    expected["selectedKey"] = "local/tmux:plain-terminal".into();
    expected["splitKey"] = Value::Null;
    // The situation room is carried verbatim in the snapshot now.
    expected["situation"] = file["workspace"]["situation"].clone();
    let snapshot = WorkspaceSnapshot::parse(&to_vec(&file).unwrap()).unwrap();
    assert_eq!(to_value(snapshot).unwrap(), expected);
}

#[test]
fn exports_only_the_requested_pin_without_overwriting_workspace_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("workspace.json");
    let output = dir.path().join("copy.json");
    let key = "primary/tmux:hq-012345abcdef";
    let raw_number = "12345.678901234567890123456789";
    let input = std::str::from_utf8(DEPLOYED).unwrap().replace(
        "\"openCodePresetMigrated\"",
        &format!("\"unknownNumber\": {raw_number}, \"openCodePresetMigrated\""),
    );
    std::fs::write(&source, &input).unwrap();
    for unavailable in [
        "primary/claude:forgotten",
        "paused/tmux:unavailable",
        "primary/tmux:missing",
    ] {
        assert!(export_pin(&source, &output, unavailable, true).is_err());
        assert!(!output.exists());
    }
    export_pin(&source, &output, key, false).unwrap();
    let exported = std::fs::read_to_string(&output).unwrap();
    let mut expected: Value = serde_json::from_str(&input).unwrap();
    expected["workspace"]["metadata"][key]["pinned"] = json!(false);
    assert_eq!(serde_json::from_str::<Value>(&exported).unwrap(), expected);
    assert!(exported.contains(raw_number));
    assert!(!WorkspaceSnapshot::load(&output).unwrap().metadata[key].pinned);
    assert!(export_pin(&source, &output, key, true).is_err());
    assert!(export_pin(&source, &source, key, false).is_err());
    assert_eq!(std::fs::read_to_string(&source).unwrap(), input);
    assert_eq!(std::fs::read_to_string(&output).unwrap(), exported);

    let new = dir.path().join("second-copy.json");
    let unpinned = "local/tmux:plain-terminal";
    export_pin(&output, &new, unpinned, true).unwrap();
    expected["workspace"]["metadata"][unpinned] = json!({"pinned":true,"notes":"","project":""});
    assert_eq!(
        from_slice::<Value>(&std::fs::read(new).unwrap()).unwrap(),
        expected
    );
}

#[test]
fn exports_only_requested_notes_and_project_with_v1_utf16_limits() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("workspace.json");
    let first = dir.path().join("project.json");
    let second = dir.path().join("notes.json");
    let cleared = dir.path().join("cleared.json");
    let key = "primary/tmux:hq-012345abcdef";
    std::fs::write(&source, DEPLOYED).unwrap();
    let project = "🧪".repeat(50);
    let notes = format!("review\n{}", "界".repeat(19_993));
    assert!(export_project(&source, &first, key, &format!("{project}!")).is_err());
    assert!(export_project(&source, &first, key, "\0").is_err());
    assert!(export_project(&source, &first, "primary/claude:forgotten", "Ops").is_err());
    assert!(export_notes(&source, &first, key, &b"bad\xff"[..]).is_err());
    assert!(export_notes(&source, &first, key, "界".repeat(20_001).as_bytes()).is_err());
    assert!(!first.exists());
    export_project(&source, &first, key, &project).unwrap();
    export_notes(&first, &second, key, notes.as_bytes()).unwrap();
    assert!(export_notes(&first, &second, key, &b"replace"[..]).is_err());
    let mut expected: Value = from_slice(DEPLOYED).unwrap();
    expected["workspace"]["metadata"][key]["project"] = json!(project);
    expected["workspace"]["metadata"][key]["notes"] = json!(notes);
    assert_eq!(
        from_slice::<Value>(&std::fs::read(&second).unwrap()).unwrap(),
        expected
    );
    assert_eq!(
        WorkspaceSnapshot::load(&second).unwrap().metadata[key].project,
        project
    );
    // Limits are UTF-16 units, as in JavaScript: an astral character uses two,
    // so 50 emoji fit a 100-unit project and 10,000 fit 20,000 notes units.
    let astral_project = dir.path().join("astral-project.json");
    let astral_notes = dir.path().join("astral-notes.json");
    export_project(&source, &astral_project, key, &"🧪".repeat(50)).unwrap();
    assert!(export_project(&source, &astral_project, key, &"🧪".repeat(51)).is_err());
    export_notes(&source, &astral_notes, key, "🧪".repeat(10_000).as_bytes()).unwrap();
    assert!(export_notes(&source, &astral_notes, key, "🧪".repeat(10_001).as_bytes()).is_err());
    export_project(&second, &cleared, key, "").unwrap();
    expected["workspace"]["metadata"][key]["project"] = json!("");
    assert_eq!(
        from_slice::<Value>(&std::fs::read(cleared).unwrap()).unwrap(),
        expected
    );
    assert_eq!(std::fs::read(source).unwrap(), DEPLOYED);
}

#[test]
fn keeps_deployed_tabs_semantics_for_duplicates_and_deleted_sessions() {
    let base: Value = from_slice(DEPLOYED).unwrap();
    let mut workspace = base["workspace"].clone();
    let first = workspace["tabs"][0].as_str().unwrap().to_owned();
    let second = workspace["tabs"][1].as_str().unwrap().to_owned();
    // Deployed `validateWorkspace` de-duplicates tabs in first-seen order and
    // keeps the last one selected; a deleted key leaves the tabs entirely.
    let mut tabs = workspace["tabs"].as_array().unwrap().clone();
    tabs.push(json!(first));
    tabs.push(json!(second));
    workspace["tabs"] = json!(tabs);
    workspace["selectedKey"] = json!(second);
    let mut saved = base.clone();
    saved["workspace"] = workspace;
    let loaded = WorkspaceSnapshot::parse(&serde_json::to_vec(&saved).unwrap()).unwrap();
    assert_eq!(loaded.tabs, vec![first.clone(), second.clone()]);
    assert_eq!(loaded.selected_key.as_deref(), Some(second.as_str()));

    saved["deletedSessions"] = json!([first.clone()]);
    let loaded = WorkspaceSnapshot::parse(&serde_json::to_vec(&saved).unwrap()).unwrap();
    assert_eq!(loaded.tabs, vec![second.clone()]);
    assert_eq!(loaded.selected_key.as_deref(), Some(second.as_str()));
    assert!(!loaded.metadata.contains_key(&first));
}

#[test]
fn rejects_unknown_layout_versions_and_cached_identity_mismatches() {
    for (path, replacement) in [
        ("/workspace/situation", json!({"version":2})),
        ("/settings/hosts/1/id", json!("primary")),
        (
            "/cachedUnits/primary/0/key",
            json!("local/tmux:hq-012345abcdef"),
        ),
        ("/cachedUnits/primary/0/id", json!("another-session")),
    ] {
        let mut file: Value = from_slice(DEPLOYED).unwrap();
        if path == "/workspace/situation" {
            file["workspace"]["situation"] = Value::Null;
        }
        *file.pointer_mut(path).unwrap() = replacement;
        assert_eq!(
            WorkspaceSnapshot::parse(&to_vec(&file).unwrap())
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::InvalidData,
            "{path}"
        );
    }
    assert!(WorkspaceSnapshot::parse(b"{").is_err());
}
