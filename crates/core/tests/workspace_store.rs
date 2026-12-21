//! Acceptance evidence for the writable production workspace store
//! (sub-issue #94): upgrade from the frozen deployed fixtures, restart
//! persistence, rollback compatibility against the deployed validation rules,
//! malformed-data recovery, unavailable hosts, duplicate session names across
//! hosts, and the single-writer boundary.
//!
//! The `deployed` module below is an independent encoding of the load-time
//! rules in `electron/config.cjs` (v0.4.19). It exists to prove that files
//! the Rust store writes would still load in the deployed application, and
//! that the deployed fixtures load here; deliberately not shared with the
//! store's own validation so a common bug cannot hide in both.

use std::path::Path;

use agentc2_core::workspace_store::{MetadataField, WorkspaceStore, discover};
use serde_json::{Value, from_slice, json};

const DEPLOYED: &[u8] = include_bytes!("../../../tests/fixtures/workspace-v1.json");
const DEPLOYED_EXPECTED: &[u8] =
    include_bytes!("../../../tests/fixtures/workspace-v1-expected.json");
const FULL: &[u8] = include_bytes!("../../../tests/fixtures/workspace-v1-full.json");

fn write_file(dir: &Path, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.join("workspace.json");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn open_fixture(bytes: &[u8]) -> (tempfile::TempDir, WorkspaceStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), bytes);
    (dir, WorkspaceStore::open(&path).unwrap())
}

fn read_file(dir: &Path) -> Value {
    from_slice(&std::fs::read(dir.join("workspace.json")).unwrap()).unwrap()
}

/// The file list a healthy store directory holds: main file, lock, and the
/// previous generation once a save happened.
fn directory_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn the_frozen_v049_fixture_loads_losslessly_and_still_feeds_the_projection() {
    let (dir, store) = open_fixture(DEPLOYED);
    // Load is lossless: the in-memory document is exactly the deployed file.
    assert_eq!(
        store.document().unwrap(),
        from_slice::<Value>(DEPLOYED).unwrap()
    );
    // The store's bytes still parse as the read-only projection, unchanged.
    let snapshot = store.snapshot().unwrap();
    assert_eq!(
        serde_json::to_value(snapshot).unwrap(),
        from_slice::<Value>(DEPLOYED_EXPECTED).unwrap()
    );
    // A metadata edit merges like the deployed setSessionPinned: other fields
    // of the existing entry survive, and the previous generation is kept.
    let key = "primary/tmux:hq-012345abcdef";
    store
        .set_session_metadata(key, MetadataField::Project, json!("Fixture 🦀 rust"))
        .unwrap();
    let mut expected = from_slice::<Value>(DEPLOYED).unwrap();
    expected["workspace"]["metadata"][key] = json!({
        "pinned": true,
        "project": "Fixture 🦀 rust",
        "notes": "local notes not included in the preview projection",
    });
    assert_eq!(read_file(dir.path()), expected);
    assert_eq!(
        std::fs::read(dir.path().join("workspace.json.bak")).unwrap(),
        DEPLOYED
    );
    // Restart sees the edit.
    drop(store);
    let reopened = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    assert_eq!(
        reopened.document().unwrap()["workspace"]["metadata"][key]["project"],
        json!("Fixture 🦀 rust")
    );
}

#[test]
fn the_full_canonical_fixture_saves_losslessly_and_preserves_unknown_fields() {
    let (dir, store) = open_fixture(FULL);
    let full = from_slice::<Value>(FULL).unwrap();
    // A layout save with the same layout is the identity.
    store.save_workspace(&full["workspace"]).unwrap();
    assert_eq!(read_file(dir.path()), full);
    // A settings save with the same settings is the identity.
    store.save_settings(&full["settings"]).unwrap();
    assert_eq!(read_file(dir.path()), full);
    // A pin edit changes exactly the one field; the unknown metadata field
    // ("color") and the unknown top-level section survive verbatim.
    let local = "local/tmux:plain-terminal";
    store
        .set_session_metadata(local, MetadataField::Pinned, json!(true))
        .unwrap();
    let mut expected = full.clone();
    expected["workspace"]["metadata"][local]["pinned"] = json!(true);
    assert_eq!(read_file(dir.path()), expected);
    assert_eq!(expected["futureSection"], full["futureSection"]);
    assert_eq!(
        expected["workspace"]["metadata"][local]["color"],
        json!("blue")
    );
    // The saved document still feeds the read-only projection.
    drop(store);
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert!(snapshot.metadata[local].pinned);
}

#[test]
fn first_launch_creates_the_deployed_default_shape_recoverably() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    assert!(path.is_file());
    let document = store.document().unwrap();
    let settings = &document["settings"];
    assert_eq!(settings["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(settings["hosts"][0]["id"], json!("default"));
    assert_eq!(settings["hosts"][0]["name"], json!("Primary server"));
    assert_eq!(settings["hosts"][0]["port"], json!(22));
    assert_eq!(settings["hosts"][0]["enabled"], json!(true));
    // The deployed default host target honors the same overrides.
    assert_eq!(
        settings["hosts"][0]["target"],
        json!(
            std::env::var("AGENTC2_HOST")
                .or_else(|_| std::env::var("AGENT_HQ_HOST"))
                .unwrap_or_else(|_| "your-ssh-host".into())
        )
    );
    let presets = settings["presets"].as_array().unwrap();
    assert_eq!(presets.len(), 5);
    let ids: Vec<&str> = presets
        .iter()
        .map(|preset| preset["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "codex",
            "claude",
            "antigravity",
            "opencode",
            "claude-openrouter"
        ]
    );
    assert_eq!(presets[0]["name"], json!("Codex"));
    assert_eq!(presets[1]["name"], json!("Claude"));
    assert_eq!(presets[2]["name"], json!("Antigravity"));
    assert_eq!(presets[2]["command"], json!("agy"));
    assert_eq!(presets[3]["name"], json!("OpenCode"));
    assert_eq!(presets[1]["attentionHooks"], json!(true));
    assert_eq!(presets[2]["attentionHooks"], json!(false));
    // claude-openrouter inherits the Claude preset.
    assert_eq!(presets[4]["provider"], json!("claude"));
    assert_eq!(presets[4]["name"], json!("Claude (OpenRouter)"));
    assert_eq!(presets[4]["command"], json!("claude3"));
    assert_eq!(settings["notifications"], json!(false));
    assert_eq!(settings["roe"], json!({"version": 1, "hostDefaults": {}}));
    assert_eq!(settings["opOrders"], json!([]));
    let workspace = &document["workspace"];
    assert_eq!(workspace["tabs"], json!([]));
    assert_eq!(workspace["selectedKey"], Value::Null);
    assert_eq!(workspace["splitKey"], Value::Null);
    assert_eq!(workspace["metadata"], json!({}));
    let situation = &workspace["situation"];
    assert_eq!(situation["version"], json!(1));
    assert_eq!(situation["anchorKey"], Value::Null);
    assert_eq!(situation["targetKey"], Value::Null);
    assert_eq!(situation["focusedPane"], json!("anchor"));
    assert_eq!(situation["groupBy"], json!("host"));
    assert_eq!(situation["callsigns"], json!({}));
    assert_eq!(situation["shortcuts"], json!({}));
    assert_eq!(situation["collapsedGroups"], json!([]));
    assert_eq!(situation["urgentFirst"], json!(false));
    assert!(
        situation["missionStartedAt"]
            .as_i64()
            .is_some_and(|at| at >= 1_577_836_800_000)
    );
    assert_eq!(document["attention"], json!([]));
    assert_eq!(document["attentionCursors"], json!({}));
    assert_eq!(document["deletedSessions"], json!([]));
    assert_eq!(
        document["cleanupState"],
        json!({"lastRuns": {}, "results": []})
    );
    assert_eq!(document["cachedUnits"], json!({}));
    assert_eq!(document["exercises"], json!([]));
    assert_eq!(document["flashResolved"], json!([]));
    assert_eq!(document["loopState"], json!({}));
    assert_eq!(document["opOrderConflicts"], json!({}));
    assert_eq!(document["openCodePresetMigrated"], json!(true));
    // The default shape loads as a valid projection, and a restart keeps it.
    assert!(store.snapshot().is_ok());
    let bytes = store.bytes().unwrap();
    drop(store);
    let reopened = WorkspaceStore::open(&path).unwrap();
    assert_eq!(
        reopened.document().unwrap(),
        from_slice::<Value>(&bytes).unwrap()
    );
    // First launch created the main file only; there is no backup yet.
    assert_eq!(
        directory_names(dir.path()),
        vec!["workspace.json", "workspace.json.lock"]
    );
}

#[test]
fn restart_persists_every_edit_and_leaves_the_rest_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), FULL);
    let key = "primary/tmux:hq-abcdef012345";
    {
        let store = WorkspaceStore::open(&path).unwrap();
        store
            .set_session_metadata(key, MetadataField::Pinned, json!(false))
            .unwrap();
        store
            .set_session_metadata(key, MetadataField::Project, json!("project after restart"))
            .unwrap();
        store
            .set_session_metadata(key, MetadataField::Notes, json!("notes after restart"))
            .unwrap();
        let document = store.document().unwrap();
        store.save_settings(&document["settings"]).unwrap();
    }
    let store = WorkspaceStore::open(&path).unwrap();
    let document = store.document().unwrap();
    let metadata = &document["workspace"]["metadata"][key];
    assert_eq!(metadata["pinned"], json!(false));
    assert_eq!(metadata["project"], json!("project after restart"));
    assert_eq!(metadata["notes"], json!("notes after restart"));
    assert_eq!(
        document["futureSection"],
        from_slice::<Value>(FULL).unwrap()["futureSection"]
    );
    assert_eq!(
        document["cachedUnits"],
        from_slice::<Value>(FULL).unwrap()["cachedUnits"]
    );
    assert_eq!(
        document["cleanupState"],
        from_slice::<Value>(FULL).unwrap()["cleanupState"]
    );
    assert_eq!(
        document["loopState"],
        from_slice::<Value>(FULL).unwrap()["loopState"]
    );
    assert_eq!(
        document["opOrderConflicts"],
        from_slice::<Value>(FULL).unwrap()["opOrderConflicts"]
    );
}

#[test]
fn a_torn_main_file_recovers_from_the_backup_generation() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), FULL);
    let key = "primary/tmux:hq-abcdef012345";
    {
        let store = WorkspaceStore::open(&path).unwrap();
        store
            .set_session_metadata(key, MetadataField::Project, json!("edit one"))
            .unwrap();
        store
            .set_session_metadata(key, MetadataField::Project, json!("edit two"))
            .unwrap();
    }
    // Simulate a torn main file from any writer: garbage on disk.
    std::fs::write(&path, b"{\"settings\": {\"ho").unwrap();
    let store = WorkspaceStore::open(&path).unwrap();
    // Recovery comes from the backup generation (the first edit), not from
    // defaults and not from the torn main file.
    let document = store.document().unwrap();
    assert_eq!(
        document["workspace"]["metadata"][key]["project"],
        json!("edit one")
    );
    assert_eq!(
        document["futureSection"],
        from_slice::<Value>(FULL).unwrap()["futureSection"]
    );
    // The next save repairs the main file and keeps the good backup intact.
    store
        .set_session_metadata(key, MetadataField::Project, json!("after recovery"))
        .unwrap();
    let repaired = read_file(dir.path());
    assert_eq!(
        repaired["workspace"]["metadata"][key]["project"],
        json!("after recovery")
    );
    // The second edit survives the repair on top of the recovered generation.
    assert_eq!(
        repaired["workspace"]["metadata"][key]["notes"],
        json!("notes survive")
    );
    let backup =
        from_slice::<Value>(&std::fs::read(dir.path().join("workspace.json.bak")).unwrap())
            .unwrap();
    // The repair save does not clobber the recovered generation: the backup
    // still holds the first edit, never the torn main file.
    assert_eq!(
        backup["workspace"]["metadata"][key]["project"],
        json!("edit one")
    );
}

#[test]
fn malformed_files_fail_recoverably_without_touching_them() {
    let full = from_slice::<Value>(FULL).unwrap();
    let mut truncated = FULL.to_vec();
    truncated.truncate(FULL.len() / 2);
    let mut wrong_version = full.clone();
    wrong_version["workspace"]["situation"]["version"] = json!(2);
    let mut too_many_tabs = full.clone();
    for index in 0..41 {
        too_many_tabs["workspace"]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!("extra/tmux:session-{index}")));
    }
    let mut invalid_tab = full.clone();
    invalid_tab["workspace"]["tabs"][0] = json!(42);
    let mut oversized_metadata = full.clone();
    for index in 0..10_000 {
        oversized_metadata["workspace"]["metadata"]
            .as_object_mut()
            .unwrap()
            .insert(
                format!("host/tmux:session-{index}"),
                json!({"pinned": false, "project": "", "notes": ""}),
            );
    }
    let mut invalid_host = full.clone();
    invalid_host["settings"]["hosts"][0]["id"] = json!("bad id!");
    let mut invalid_callsign = full.clone();
    invalid_callsign["workspace"]["situation"]["callsigns"]["primary/tmux:hq-abcdef012345"] =
        json!("00");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("truncated JSON", truncated),
        (
            "wrong situation version",
            serde_json::to_vec(&wrong_version).unwrap(),
        ),
        ("41 tabs", serde_json::to_vec(&too_many_tabs).unwrap()),
        ("non-string tab", serde_json::to_vec(&invalid_tab).unwrap()),
        (
            "oversized metadata",
            serde_json::to_vec(&oversized_metadata).unwrap(),
        ),
        (
            "invalid host id",
            serde_json::to_vec(&invalid_host).unwrap(),
        ),
        (
            "invalid callsign",
            serde_json::to_vec(&invalid_callsign).unwrap(),
        ),
    ];
    for (label, bytes) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), &bytes);
        let error = WorkspaceStore::open(&path).err().unwrap();
        // Validation errors now propagate with their own kind instead of a
        // single masked message: the contract is that the file fails without
        // being touched, not that every rejection shares one kind.
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
            ),
            "{label} must fail recoverably"
        );
        // The malformed file is never rewritten, and no backup was invented.
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{label}");
        assert!(!dir.path().join("workspace.json.bak").exists(), "{label}");
    }
}

#[test]
fn unavailable_hosts_and_disabled_theaters_do_not_block_load_or_save() {
    // The deployed fixture keeps an unreachable SSH target, a disabled
    // theater, and cached units for a session that is no longer live.
    let (dir, store) = open_fixture(DEPLOYED);
    let document = store.document().unwrap();
    // A JSON object's key order is not significant, and preserve_order makes
    // iteration follow the file's order, so assert the key set order-independently.
    let mut cached_unit_keys = document["cachedUnits"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    cached_unit_keys.sort();
    assert_eq!(cached_unit_keys, vec!["local", "paused", "primary"]);
    // The disabled theater stays in the document but never reaches the
    // projection, and nothing in the store contacts any host.
    let snapshot = store.snapshot().unwrap();
    assert!(!snapshot.hosts.iter().any(|host| host.id == "paused"));
    store
        .set_session_metadata(
            "primary/tmux:hq-012345abcdef",
            MetadataField::Notes,
            json!("saved with unreachable hosts"),
        )
        .unwrap();
    assert_eq!(
        directory_names(dir.path()),
        vec![
            "workspace.json",
            "workspace.json.bak",
            "workspace.json.lock"
        ]
    );
}

#[test]
fn identical_session_names_on_different_hosts_stay_separate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let mut document = from_slice::<Value>(FULL).unwrap();
    document["settings"]["hosts"] = json!([
        {"id": "alpha", "name": "Alpha", "target": "alpha.example.invalid", "port": 22, "enabled": true},
        {"id": "beta", "name": "Beta", "target": "beta.example.invalid", "port": 22, "enabled": true},
    ]);
    document["cachedUnits"] = json!({
        "alpha": [{
            "canAttach": true, "canInterrupt": false, "canResume": false, "canStop": false,
            "cwd": "", "exitCode": null, "id": "shared-name", "key": "alpha/tmux:shared-name",
            "kind": "managed", "managed": true, "presetId": "", "presetName": "",
            "provider": "codex", "repository": "", "roeProfile": "unknown", "state": "live",
            "title": "Alpha shared", "transport": "terminal", "updatedAt": null,
            "worktreeOperation": ""
        }],
        "beta": [{
            "canAttach": true, "canInterrupt": false, "canResume": false, "canStop": false,
            "cwd": "", "exitCode": null, "id": "shared-name", "key": "beta/tmux:shared-name",
            "kind": "managed", "managed": true, "presetId": "", "presetName": "",
            "provider": "codex", "repository": "", "roeProfile": "unknown", "state": "live",
            "title": "Beta shared", "transport": "terminal", "updatedAt": null,
            "worktreeOperation": ""
        }],
    });
    document["workspace"]["tabs"] = json!(["alpha/tmux:shared-name", "beta/tmux:shared-name"]);
    document["workspace"]["metadata"] = json!({});
    document["workspace"]["situation"]["anchorKey"] = json!("alpha/tmux:shared-name");
    document["workspace"]["situation"]["targetKey"] = json!("beta/tmux:shared-name");
    document["workspace"]["situation"]["callsigns"] = json!({});
    document["workspace"]["situation"]["shortcuts"] = json!({});
    // The fixture's cleanup policy and ROE default reference the removed
    // hosts; the deployed rules require those to name live hosts.
    document["settings"]["cleanup"] = json!([]);
    document["settings"]["roe"] = json!({"version": 1, "hostDefaults": {}});
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let store = WorkspaceStore::open(&path).unwrap();
    store
        .set_session_metadata("alpha/tmux:shared-name", MetadataField::Pinned, json!(true))
        .unwrap();
    let saved = read_file(dir.path());
    assert_eq!(
        saved["workspace"]["metadata"]["alpha/tmux:shared-name"]["pinned"],
        json!(true)
    );
    // The identical name on the other host is untouched, and both keys keep
    // their own metadata entries.
    assert!(
        saved["workspace"]["metadata"]
            .get("beta/tmux:shared-name")
            .is_none()
    );
    store
        .set_session_metadata(
            "beta/tmux:shared-name",
            MetadataField::Project,
            json!("beta only"),
        )
        .unwrap();
    let saved = read_file(dir.path());
    assert_eq!(
        saved["workspace"]["metadata"]["beta/tmux:shared-name"]["project"],
        json!("beta only")
    );
    assert_eq!(
        saved["workspace"]["metadata"]["alpha/tmux:shared-name"]["pinned"],
        json!(true)
    );
    drop(store);
    let store = WorkspaceStore::open(&path).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert!(snapshot.metadata.contains_key("alpha/tmux:shared-name"));
    assert!(snapshot.metadata.contains_key("beta/tmux:shared-name"));
}

#[test]
fn a_second_store_cannot_open_while_the_first_is_alive() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), FULL);
    let first = WorkspaceStore::open(&path).unwrap();
    let second = WorkspaceStore::open(&path).err().unwrap();
    assert_eq!(second.kind(), std::io::ErrorKind::WouldBlock);
    assert!(
        second.to_string().contains("Another process"),
        "single-writer boundary must name the conflict: {second}"
    );
    // The first owner keeps saving while the boundary holds.
    first
        .set_session_metadata(
            "primary/tmux:hq-abcdef012345",
            MetadataField::Pinned,
            json!(false),
        )
        .unwrap();
    drop(first);
    let second = WorkspaceStore::open(&path).unwrap();
    assert_eq!(
        second.document().unwrap()["workspace"]["metadata"]["primary/tmux:hq-abcdef012345"]["pinned"],
        json!(false)
    );
}

#[test]
fn the_open_code_preset_migration_runs_once_and_persists() {
    // A pre-0.4.x file: no migration flag, no OpenCode preset.
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = from_slice::<Value>(FULL).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("openCodePresetMigrated");
    legacy["settings"]["presets"] = json!([]);
    let path = write_file(dir.path(), &serde_json::to_vec(&legacy).unwrap());
    let store = WorkspaceStore::open(&path).unwrap();
    let document = store.document().unwrap();
    assert_eq!(document["openCodePresetMigrated"], json!(true));
    let presets = document["settings"]["presets"].as_array().unwrap();
    assert_eq!(presets.len(), 1);
    assert_eq!(presets[0]["id"], json!("opencode"));
    assert_eq!(presets[0]["provider"], json!("opencode"));
    assert_eq!(presets[0]["command"], json!("opencode"));
    // The migration persisted once; the backup holds the pre-migration file.
    assert_eq!(
        std::fs::read(dir.path().join("workspace.json.bak")).unwrap(),
        serde_json::to_vec(&legacy).unwrap()
    );
    drop(store);
    let before = std::fs::read(&path).unwrap();
    let store = WorkspaceStore::open(&path).unwrap();
    // A second open neither re-migrates nor rewrites anything.
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        std::fs::read(dir.path().join("workspace.json.bak")).unwrap(),
        serde_json::to_vec(&legacy).unwrap()
    );
    drop(store);

    // A file that already has the OpenCode preset only gets the flag.
    let dir = tempfile::tempdir().unwrap();
    let mut migrated = from_slice::<Value>(FULL).unwrap();
    migrated
        .as_object_mut()
        .unwrap()
        .remove("openCodePresetMigrated");
    let opencode = json!({
        "args": "", "attentionHooks": false, "command": "opencode", "cwd": "",
        "fullPermissions": true, "hostId": "", "id": "opencode", "instructions": "",
        "name": "OpenCode", "provider": "opencode",
    });
    migrated["settings"]["presets"]
        .as_array_mut()
        .unwrap()
        .push(opencode);
    let path = write_file(dir.path(), &serde_json::to_vec(&migrated).unwrap());
    let store = WorkspaceStore::open(&path).unwrap();
    assert_eq!(
        store.document().unwrap()["openCodePresetMigrated"],
        json!(true)
    );
    assert_eq!(
        store.document().unwrap()["settings"]["presets"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // At the preset cap with no OpenCode preset, the deployed loader does not
    // migrate; the flag stays unset and the file stays untouched.
    let dir = tempfile::tempdir().unwrap();
    let mut capped = from_slice::<Value>(FULL).unwrap();
    capped
        .as_object_mut()
        .unwrap()
        .remove("openCodePresetMigrated");
    let presets: Vec<Value> = (0..100)
        .map(|index| {
            json!({
                "args": "", "attentionHooks": false, "command": "codex", "cwd": "",
                "fullPermissions": true, "hostId": "", "id": format!("p{index}"),
                "instructions": "", "name": format!("P{index}"), "provider": "codex",
            })
        })
        .collect();
    capped["settings"]["presets"] = Value::Array(presets);
    let path = write_file(dir.path(), &serde_json::to_vec(&capped).unwrap());
    let store = WorkspaceStore::open(&path).unwrap();
    assert!(
        store
            .document()
            .unwrap()
            .get("openCodePresetMigrated")
            .is_none()
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        serde_json::to_vec(&capped).unwrap()
    );
}

#[test]
fn discover_resolves_overrides_and_platform_names_like_the_deployed_app() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path();
    assert_eq!(
        discover(Some(base), [None, None]).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    for name in ["Agent HQ", "agent-hq", "agentc2", "AgentC2"] {
        let directory = base.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("workspace.json");
        std::fs::write(&file, b"{}").unwrap();
        assert_eq!(
            discover(Some(base), [None, None])
                .unwrap()
                .canonicalize()
                .unwrap(),
            file.canonicalize().unwrap()
        );
    }
    // An explicit override never falls back, and the legacy override only
    // applies when the current one is empty.
    assert_eq!(
        discover(
            Some(base),
            [Some("".into()), Some("legacy override".into())]
        )
        .unwrap(),
        std::path::PathBuf::from("legacy override").join("workspace.json")
    );
    assert_eq!(
        discover(
            None,
            [
                Some("current override".into()),
                Some("legacy override".into())
            ]
        )
        .unwrap(),
        std::path::PathBuf::from("current override").join("workspace.json")
    );
}

#[test]
fn rust_written_files_pass_the_deployed_validation_rules() {
    // Baseline: the frozen deployed fixture satisfies the encoded rules.
    assert!(deployed::validate_document(&from_slice::<Value>(DEPLOYED).unwrap()).is_ok());
    assert!(deployed::validate_document(&from_slice::<Value>(FULL).unwrap()).is_ok());
    // The encoded rules actually reject corruption (they are not a rubber
    // stamp): a wrong situation version and an oversized tab list both fail.
    let mut corrupted = from_slice::<Value>(FULL).unwrap();
    corrupted["workspace"]["situation"]["version"] = json!(2);
    assert!(deployed::validate_document(&corrupted).is_err());
    corrupted = from_slice::<Value>(FULL).unwrap();
    for index in 0..41 {
        corrupted["workspace"]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!("extra/tmux:session-{index}")));
    }
    assert!(deployed::validate_document(&corrupted).is_err());
    // First launch, layout saves, settings saves, and metadata edits all
    // produce files the deployed application would still load.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    assert!(deployed::validate_document(&store.document().unwrap()).is_ok());
    let full = from_slice::<Value>(FULL).unwrap();
    // Publish the fixture session like a live inventory would: a layout
    // write must not create eligibility for a session on its own.
    store
        .sync_cached_units(
            "primary",
            vec![json!({
                "key": "primary/tmux:hq-abcdef012345",
                "id": "hq-abcdef012345",
                "provider": "terminal",
                "kind": "external-tmux",
                "title": "fixture",
                "cwd": "",
                "state": "idle",
            })],
        )
        .unwrap();
    store.save_workspace(&full["workspace"]).unwrap();
    store.save_settings(&full["settings"]).unwrap();
    store
        .set_session_metadata(
            "primary/tmux:hq-abcdef012345",
            MetadataField::Pinned,
            json!(false),
        )
        .unwrap();
    store
        .set_session_metadata(
            "primary/tmux:hq-abcdef012345",
            MetadataField::Notes,
            json!("rollback evidence"),
        )
        .unwrap();
    let saved = read_file(dir.path());
    assert!(
        deployed::validate_document(&saved).is_ok(),
        "the Rust-written file must load in the deployed app"
    );
    // The version-field semantics are the deployed rejection rule: anything
    // but 1 fails, in both directions.
    let mut wrong = saved.clone();
    wrong["workspace"]["situation"]["version"] = json!(0);
    assert!(deployed::validate_document(&wrong).is_err());
}

#[test]
fn layout_saves_follow_the_deployed_deleted_session_and_metadata_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_file(dir.path(), FULL);
    let store = WorkspaceStore::open(&path).unwrap();
    // The frozen FULL fixture records "primary/claude:forgotten" as deleted.
    assert_eq!(
        store.document().unwrap()["deletedSessions"],
        json!(["primary/claude:forgotten"])
    );
    // A stale layout snapshot cannot resurrect deleted sessions or overwrite
    // live metadata: exactly the deployed saveWorkspace rules.
    let mut layout = from_slice::<Value>(FULL).unwrap()["workspace"].clone();
    layout["tabs"] = json!(["primary/claude:forgotten", "local/tmux:plain-terminal"]);
    layout["selectedKey"] = json!("primary/claude:forgotten");
    layout["splitKey"] = json!("primary/claude:forgotten");
    layout["situation"]["anchorKey"] = json!("primary/claude:forgotten");
    layout["situation"]["targetKey"] = json!("primary/claude:forgotten");
    layout["situation"]["callsigns"] = json!({
        "primary/claude:forgotten": "09",
        "local/tmux:plain-terminal": "12",
    });
    // The stale snapshot tries to pin the live session down and revive a
    // deleted one; neither may win.
    layout["metadata"]["primary/tmux:hq-abcdef012345"] =
        json!({"pinned": false, "project": "stale", "notes": "stale"});
    layout["metadata"]["primary/claude:forgotten"] =
        json!({"pinned": true, "project": "revived", "notes": ""});
    store.save_workspace(&layout).unwrap();
    let saved = read_file(dir.path());
    // The deleted session leaves tabs, selection, split, anchor, target,
    // callsigns, and any metadata that tried to carry it.
    assert_eq!(
        saved["workspace"]["tabs"],
        json!(["local/tmux:plain-terminal"])
    );
    // Both slots resolved to null after tombstone filtering, so the deployed
    // re-validation clears the selection entirely: a selected tab whose
    // anchor and target are both gone is cleared, not kept (the stale snapshot
    // must not resurrect it through the selectedKey fallback either).
    assert_eq!(saved["workspace"]["selectedKey"], Value::Null);
    assert_eq!(saved["workspace"]["splitKey"], Value::Null);
    assert_eq!(saved["workspace"]["situation"]["anchorKey"], Value::Null);
    assert_eq!(saved["workspace"]["situation"]["targetKey"], Value::Null);
    assert!(
        saved["workspace"]["situation"]["callsigns"]
            .get("primary/claude:forgotten")
            .is_none()
    );
    assert_eq!(
        saved["workspace"]["situation"]["callsigns"]["local/tmux:plain-terminal"],
        json!("12")
    );
    assert!(
        saved["workspace"]["metadata"]
            .get("primary/claude:forgotten")
            .is_none()
    );
    // The existing entry wins whole: its live pinned/project/notes survive
    // the stale snapshot, including its unknown "color" field.
    assert_eq!(
        saved["workspace"]["metadata"]["primary/tmux:hq-abcdef012345"],
        json!({"notes": "notes survive", "pinned": true, "project": "Fixture 🦀"})
    );
    assert_eq!(
        saved["workspace"]["metadata"]["local/tmux:plain-terminal"],
        json!({"color": "blue", "notes": "", "pinned": false, "project": ""})
    );
}

/// An independent encoding of the `electron/config.cjs` load-time rules
/// (v0.4.19). Kept deliberately separate from the store's own validation so
/// the rollback test cannot pass on a shared misunderstanding.
/// The repository root, for locating the deployed `electron/config.cjs` from
/// the test binary.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Run a Node script against the real deployed `electron/config.cjs` Store.
/// The deployed round-trip evidence needs the actual v0.4.19 loader and
/// writer, not a Rust re-encoding of them.
fn run_deployed_script(script: &str, args: &[&Path]) {
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join("deployed-round-trip.cjs");
    std::fs::write(&script_path, script).unwrap();
    let mut command = std::process::Command::new("node");
    command.arg(&script_path);
    for arg in args {
        command.arg(arg);
    }
    // The scripts read the workspace directory from argv[2] and the repository
    // root from argv[3] (argv[1] is the script itself).
    command.arg(REPO_ROOT);
    let output = command.output().unwrap_or_else(|error| {
        panic!("the deployed round-trip needs node on PATH: {error}");
    });
    assert!(
        output.status.success(),
        "the deployed script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Electron writes a first-launch workspace through the real deployed Store,
/// Rust loads it losslessly and edits it, Electron loads the Rust-written
/// file (its constructor runs the real deployed validation) and makes its own
/// edit, and Rust sees both edits after a restart. Every hop must load and
/// save the other's writes without a corruption-recovery path.
#[test]
fn electron_and_rust_round_trip_through_the_real_deployed_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    // Phase 1: the deployed Electron app creates and writes the workspace.
    run_deployed_script(
        r#"
const path = require('node:path');
const { Store } = require(path.join(process.argv[3], 'electron', 'config.cjs'));
const store = new Store(process.argv[2]);
store.data.settings.hosts[0].name = 'Round trip host';
store.save('settings', store.data.settings);
store.saveWorkspace({
  tabs: ['default/tmux:roundtrip-000000000000'],
  selectedKey: 'default/tmux:roundtrip-000000000000',
  splitKey: null,
  metadata: { 'default/tmux:roundtrip-000000000000': { pinned: true, project: 'electron', notes: '' } },
  situation: {
    version: 1,
    anchorKey: 'default/tmux:roundtrip-000000000000',
    targetKey: null,
    focusedPane: 'anchor',
    callsigns: {},
    groupBy: 'host',
    collapsedGroups: [],
    urgentFirst: false,
    rosterCollapsed: false,
    zen: false,
    ligatures: false,
    shortcuts: {},
    missionStartedAt: Date.now(),
  },
});
// saveWorkspace resets pinned from the live metadata, so the pin goes through
// the metadata mutation API, as the deployed service does.
store.setSessionPinned('default/tmux:roundtrip-000000000000', true);
"#,
        &[dir.path()],
    );
    assert!(path.exists(), "the deployed Store must persist the file");
    let electron_document: Value = from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        electron_document["settings"]["hosts"][0]["name"],
        json!("Round trip host")
    );
    assert_eq!(
        electron_document["workspace"]["metadata"]["default/tmux:roundtrip-000000000000"]["pinned"],
        json!(true)
    );
    // Phase 2: the Rust store loads the Electron-written file losslessly and
    // edits it through the shared writer. Scoped so its lock is released
    // before phase 4 reopens the same directory.
    {
        let store = WorkspaceStore::open(&path).unwrap();
        assert_eq!(store.document().unwrap(), electron_document);
        store
            .set_session_metadata(
                "default/tmux:roundtrip-000000000000",
                MetadataField::Notes,
                json!("rust edit"),
            )
            .unwrap();
    }
    // Phase 3: Electron loads the Rust-written file — its constructor runs
    // the real deployed validation, so an incompatible shape throws here —
    // and makes its own edit through the real Store API.
    run_deployed_script(
        r#"
const path = require('node:path');
const { Store } = require(path.join(process.argv[3], 'electron', 'config.cjs'));
const store = new Store(process.argv[2]);
const notes = store.data.workspace.metadata['default/tmux:roundtrip-000000000000']?.notes;
if (notes !== 'rust edit') {
  console.error('the Rust edit did not survive the Electron load');
  process.exit(1);
}
store.setSessionPinned('default/tmux:roundtrip-000000000001', true);
"#,
        &[dir.path()],
    );
    // Phase 4: after a restart, the Rust store sees both edits.
    let store = WorkspaceStore::open(&path).unwrap();
    assert_eq!(
        store.document().unwrap()["workspace"]["metadata"]["default/tmux:roundtrip-000000000000"]["notes"],
        json!("rust edit")
    );
    assert_eq!(
        store.document().unwrap()["workspace"]["metadata"]["default/tmux:roundtrip-000000000001"]["pinned"],
        json!(true)
    );
}

/// The deployed Electron app can write the same file from another process at
/// any time (it does not take the Rust lock). A write landing between the
/// Rust store's load and its next save must be rebased onto, not clobbered
/// from the stale cache — and no managed session needs to stop for it.
#[test]
fn an_electron_write_between_rust_load_and_save_is_rebased() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    // The Rust store opens first (first launch creates the defaults).
    let store = WorkspaceStore::open(&path).unwrap();
    let key = "default/tmux:roundtrip-000000000000";
    // Publish the session like a live inventory would; the layout API must
    // not create eligibility for a session on its own.
    store
        .sync_cached_units(
            "default",
            vec![json!({
                "key": key,
                "id": "roundtrip-000000000000",
                "provider": "terminal",
                "kind": "external-tmux",
                "title": "roundtrip",
                "cwd": "",
                "state": "idle",
            })],
        )
        .unwrap();
    // A separate Electron process writes the same file while the Rust store
    // is alive.
    run_deployed_script(
        r#"
const path = require('node:path');
const { Store } = require(path.join(process.argv[3], 'electron', 'config.cjs'));
const store = new Store(process.argv[2]);
store.data.settings.hosts[0].name = 'Renamed by Electron process';
store.save('settings', store.data.settings);
"#,
        &[dir.path()],
    );
    // The pending Rust edit applies on top of the Electron change.
    store
        .set_session_metadata(key, MetadataField::Notes, json!("rust after electron"))
        .unwrap();
    let saved: Value = from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["settings"]["hosts"][0]["name"],
        json!("Renamed by Electron process")
    );
    assert_eq!(
        saved["workspace"]["metadata"][key]["notes"],
        json!("rust after electron")
    );
    // The live document rebased as well, so the next save cannot clobber it.
    assert_eq!(
        store.document().unwrap()["settings"]["hosts"][0]["name"],
        json!("Renamed by Electron process")
    );
}

/// Both cross-process write orders survive while a managed session keeps
/// running. Order B: a long-lived Electron process holds a cache loaded
/// before a Rust commit, then saves settings — the fresh reload inside the
/// deployed `update` must keep the Rust edit instead of clobbering it from
/// the stale cache. Order A: Electron commits first, and the Rust store
/// rebases on its next save. Both orders run through the real deployed
/// Store against a live tmux session.
// The live-session check needs tmux, node, and flock behavior provisioned
// together, which only the Linux runners have; the cross-process write-order
// coverage stays there.
#[cfg(target_os = "linux")]
#[test]
fn both_write_orders_survive_across_processes_with_a_live_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.json");
    let store = WorkspaceStore::open(&path).unwrap();
    let key = "default/tmux:roundtrip-000000000000";
    store
        .sync_cached_units(
            "default",
            vec![json!({
                "key": key,
                "id": "roundtrip-000000000000",
                "provider": "terminal",
                "kind": "external-tmux",
                "title": "roundtrip",
                "cwd": "",
                "state": "idle",
            })],
        )
        .unwrap();

    // The managed session keeps running through both orders.
    let session = format!("agentc2-f1-{}", std::process::id());
    let status = std::process::Command::new("tmux")
        .args(["new-session", "-d", "-s", &session, "sleep", "300"])
        .status()
        .expect("tmux must be available for the live-session check");
    assert!(status.success(), "could not start the live fixture session");

    // ---- Order B: Rust commits while a long-lived Electron cache is stale ----
    let markers = tempfile::tempdir().unwrap();
    let script_path = markers.path().join("stale-electron.cjs");
    std::fs::write(
        &script_path,
        r#"
const path = require('node:path');
const fs = require('node:fs');
const { Store } = require(path.join(process.argv[3], 'electron', 'config.cjs'));
const store = new Store(process.argv[2]);
// The cache is loaded. Signal readiness, then wait for the Rust commit.
fs.writeFileSync(path.join(process.argv[4], 'electron-ready'), 'ready');
const deadline = Date.now() + 15000;
while (!fs.existsSync(path.join(process.argv[4], 'rust-committed'))) {
  if (Date.now() > deadline) process.exit(1);
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 25);
}
store.data.settings.hosts[0].name = 'Renamed by Electron process';
store.save('settings', store.data.settings);
fs.writeFileSync(path.join(process.argv[4], 'electron-saved'), 'saved');
"#,
    )
    .unwrap();
    let mut electron = std::process::Command::new("node");
    electron.arg(&script_path);
    electron.arg(dir.path());
    electron.arg(REPO_ROOT);
    electron.arg(markers.path());
    let electron = electron.spawn().unwrap_or_else(|error| {
        panic!("the both-orders test needs node on PATH: {error}");
    });

    // Wait for the Electron cache to load, then commit the Rust edit.
    let ready = markers.path().join("electron-ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the Electron process never became ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    store
        .set_session_metadata(key, MetadataField::Notes, json!("rust before electron"))
        .unwrap();
    std::fs::write(markers.path().join("rust-committed"), "committed").unwrap();
    let output = electron.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the stale-cache Electron save failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved: Value = from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["settings"]["hosts"][0]["name"],
        json!("Renamed by Electron process")
    );
    // The stale cache did not clobber the Rust edit: the fresh reload inside
    // `update` preserved it.
    assert_eq!(
        saved["workspace"]["metadata"][key]["notes"],
        json!("rust before electron")
    );
    assert!(
        live_session(&session),
        "the managed session must survive order B"
    );
    // The commit mutex is released after the write.
    assert!(!dir.path().join("workspace.json.commit.lock").exists());

    // ---- Order A: Electron commits first, Rust rebases on the next save ----
    run_deployed_script(
        r#"
const path = require('node:path');
const { Store } = require(path.join(process.argv[3], 'electron', 'config.cjs'));
const store = new Store(process.argv[2]);
store.data.settings.hosts[0].name = 'Renamed by Electron process A';
store.save('settings', store.data.settings);
"#,
        &[dir.path()],
    );
    store
        .set_session_metadata(key, MetadataField::Notes, json!("rust after electron"))
        .unwrap();
    let saved: Value = from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["settings"]["hosts"][0]["name"],
        json!("Renamed by Electron process A")
    );
    assert_eq!(
        saved["workspace"]["metadata"][key]["notes"],
        json!("rust after electron")
    );
    // The live document rebased as well, so the next save cannot clobber it.
    assert_eq!(
        store.document().unwrap()["settings"]["hosts"][0]["name"],
        json!("Renamed by Electron process A")
    );
    assert!(
        live_session(&session),
        "the managed session must survive order A"
    );

    let status = std::process::Command::new("tmux")
        .args(["kill-session", "-t", &session])
        .status()
        .unwrap();
    assert!(status.success(), "could not clean up the fixture session");
}

#[cfg(target_os = "linux")]
fn live_session(session: &str) -> bool {
    std::process::Command::new("tmux")
        .args(["has-session", "-t", session])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// A stale inventory reply must not resurrect a tombstoned session: the
/// cache write filters against the CURRENT deletedSessions inside the store
/// commit, the way the deployed setCachedUnits cannot undo forgetSessions.
#[test]
fn a_stale_inventory_sync_cannot_resurrect_a_tombstoned_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = WorkspaceStore::open(&dir.path().join("workspace.json")).unwrap();
    store
        .forget_sessions(&["default/claude:gone".to_string()])
        .unwrap();
    store
        .sync_cached_units(
            "default",
            vec![
                json!({
                    "key": "default/claude:gone",
                    "id": "gone",
                    "provider": "claude",
                    "kind": "conversation",
                    "title": "Gone",
                    "updatedAt": "2020-01-01T00:00:00Z",
                }),
                json!({
                    "key": "default/claude:live",
                    "id": "live",
                    "provider": "claude",
                    "kind": "conversation",
                    "title": "Live",
                    "updatedAt": "2020-01-01T00:00:00Z",
                }),
            ],
        )
        .unwrap();
    let cached = store.document().unwrap()["cachedUnits"]["default"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(cached.len(), 1, "the tombstoned row must stay filtered");
    assert_eq!(cached[0]["key"], json!("default/claude:live"));
}

mod deployed {
    use serde_json::{Value, json};

    fn text(value: &Value, max: usize) -> Result<(), String> {
        match value {
            Value::String(text) if text.encode_utf16().count() <= max && !text.contains('\0') => {
                Ok(())
            }
            _ => Err("Invalid configuration text".into()),
        }
    }

    fn valid_id(value: Option<&Value>) -> bool {
        value.and_then(Value::as_str).is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 80
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
    }

    /// ENV_NAME from config.cjs: `^[A-Z_][A-Z0-9_]*$`.
    fn valid_deployed_env_name(name: &str) -> bool {
        let mut characters = name.chars();
        let Some(first) = characters.next() else {
            return false;
        };
        (first.is_ascii_uppercase() || first == '_')
            && characters.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    }

    /// HEADER_NAME from config.cjs: `^[A-Za-z0-9-]{1,80}$`.
    fn valid_deployed_header_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 80
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }

    fn valid_session_pin(key: &Value) -> bool {
        let Some(key) = key.as_str() else {
            return false;
        };
        if key.encode_utf16().count() > 300 {
            return false;
        }
        let Some((host, rest)) = key.split_once('/') else {
            return false;
        };
        if host.is_empty()
            || host.len() > 80
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return false;
        }
        let Some((kind, id)) = rest.split_once(':') else {
            return false;
        };
        [
            "tmux",
            "process",
            "codex",
            "claude",
            "antigravity",
            "opencode",
        ]
        .contains(&kind)
            && !id.is_empty()
            && id.len() <= 200
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
    }

    fn truthy(value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(number)) => number
                .as_f64()
                .is_some_and(|value| value != 0.0 && !value.is_nan()),
            Some(Value::String(text)) => !text.is_empty(),
            Some(_) => true,
        }
    }

    /// `validateWorkspace`, including the situation rules.
    pub fn validate_workspace(workspace: &Value) -> Result<(), String> {
        let object = workspace.as_object().ok_or("Invalid workspace")?;
        let tabs = object
            .get("tabs")
            .and_then(Value::as_array)
            .filter(|tabs| tabs.len() <= 40)
            .ok_or("Invalid workspace")?;
        for tab in tabs {
            text(tab, 300)?;
        }
        let metadata = object
            .get("metadata")
            .and_then(Value::as_object)
            .ok_or("Invalid workspace")?;
        if metadata.len() > 10_000 {
            return Err("Invalid workspace".into());
        }
        for (key, entry) in metadata {
            text(&json!(key), 300)?;
            // The deployed loader coerces non-object entries to empty ones;
            // only the bounded fields can fail.
            if let Some(project) = entry.get("project").filter(|value| truthy(Some(value))) {
                text(project, 100)?;
            }
            if let Some(notes) = entry.get("notes").filter(|value| truthy(Some(value))) {
                text(notes, 20_000)?;
            }
        }
        let source = match object.get("situation") {
            None | Some(Value::Null) => json!({}),
            Some(source) => source.clone(),
        };
        if !source.is_object() {
            return Err("Unsupported Situation Room workspace".into());
        }
        let source = source.as_object().expect("object above");
        if let Some(version) = source.get("version")
            && version != &json!(1)
        {
            return Err("Unsupported Situation Room workspace".into());
        }
        let slot = |value: Option<&Value>| -> Result<(), String> {
            match value {
                Some(value) if !truthy(Some(value)) => Ok(()),
                Some(value) => text(value, 300),
                None => Ok(()),
            }
        };
        slot(source.get("anchorKey"))?;
        slot(source.get("targetKey"))?;
        slot(object.get("selectedKey"))?;
        slot(object.get("splitKey"))?;
        if let Some(callsigns) = source.get("callsigns").filter(|value| !value.is_null()) {
            let callsigns = callsigns
                .as_object()
                .ok_or("Invalid Situation Room callsigns")?;
            let mut used = Vec::new();
            for (key, callsign) in callsigns {
                if !valid_session_pin(&json!(key)) {
                    return Err("Invalid session pin".into());
                }
                let callsign = callsign
                    .as_str()
                    .filter(|callsign| {
                        callsign.len() == 2
                            && matches!(
                                (callsign.as_bytes()[0], callsign.as_bytes()[1]),
                                (b'0', b'1'..=b'9') | (b'1'..=b'9', b'0'..=b'9')
                            )
                    })
                    .ok_or("Callsigns must be unique from 01 to 99")?;
                if used.contains(&callsign) {
                    return Err("Callsigns must be unique from 01 to 99".into());
                }
                used.push(callsign);
            }
        }
        if let Some(shortcuts) = source.get("shortcuts").filter(|value| !value.is_null()) {
            let shortcuts = shortcuts
                .as_object()
                .ok_or("Invalid Situation Room shortcuts")?;
            if shortcuts.len() > 50 {
                return Err("Too many keyboard overrides".into());
            }
            for (key, shortcut) in shortcuts {
                text(&json!(key), 60)?;
                text(shortcut, 80)?;
            }
        }
        if let Some(groups) = source
            .get("collapsedGroups")
            .filter(|value| !value.is_null())
        {
            let groups = groups
                .as_array()
                .ok_or("Invalid Situation Room collapsed groups")?;
            for group in groups {
                text(group, 4096)?;
            }
        }
        Ok(())
    }

    /// `validateSettings`: hosts, presets, cleanup policies, ROE, and the
    /// OpOrder envelope.
    pub fn validate_settings(settings: &Value) -> Result<(), String> {
        let object = settings.as_object().ok_or("Invalid configuration")?;
        let hosts = object
            .get("hosts")
            .and_then(Value::as_array)
            .filter(|hosts| !hosts.is_empty() && hosts.len() <= 30)
            .ok_or("Configure between 1 and 30 hosts and at most 100 presets")?;
        let presets = object
            .get("presets")
            .and_then(Value::as_array)
            .filter(|presets| presets.len() <= 100)
            .ok_or("Configure between 1 and 30 hosts and at most 100 presets")?;
        let mut ids = Vec::new();
        let mut local = false;
        for host in hosts {
            let host = host.as_object().ok_or("Invalid host")?;
            if !valid_id(host.get("id")) || ids.contains(&host["id"]) {
                return Err("Invalid host".into());
            }
            ids.push(host["id"].clone());
            text(host.get("name").unwrap_or(&Value::Null), 100)?;
            let kind = host.get("kind").and_then(Value::as_str);
            if let Some(kind) = kind
                && !["ssh", "local"].contains(&kind)
            {
                return Err("Invalid host connection type".into());
            }
            if kind == Some("local") {
                if local {
                    return Err("Configure only one local host".into());
                }
                local = true;
                continue;
            }
            let target = host
                .get("target")
                .and_then(Value::as_str)
                .filter(|target| target.encode_utf16().count() <= 255)
                .ok_or("Invalid host target")?;
            let trimmed = target.trim();
            let valid_target = !trimmed.is_empty()
                && trimmed
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && trimmed
                    .bytes()
                    .skip(1)
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.@:[]-".contains(&byte));
            if !valid_target {
                return Err("Use an SSH config alias or user@hostname for the host target".into());
            }
            let port = match host.get("port") {
                Some(Value::Number(number)) => number.as_f64(),
                Some(Value::String(text)) => text.parse::<f64>().ok(),
                _ => None,
            };
            let port = port.filter(|port| port.fract() == 0.0 && (1.0..=65535.0).contains(port));
            if port.is_none() {
                return Err("SSH port must be between 1 and 65535".into());
            }
        }
        if !hosts.iter().any(|host| truthy(host.get("enabled"))) {
            return Err("Enable at least one host".into());
        }
        let host_ids: Vec<Value> = hosts.iter().map(|host| host["id"].clone()).collect();
        // The deployed validateSettings clears the id set between hosts and
        // presets (config.cjs `ids.clear()`): the two are separate namespaces,
        // so a host and a preset may share an id.
        ids.clear();
        for preset in presets {
            let preset = preset.as_object().ok_or("Invalid launch preset")?;
            if !valid_id(preset.get("id"))
                || ids.contains(&preset["id"])
                || !["codex", "claude", "antigravity", "opencode"]
                    .contains(&preset["provider"].as_str().unwrap_or_default())
            {
                return Err("Invalid launch preset".into());
            }
            ids.push(preset["id"].clone());
            let command = preset
                .get("command")
                .and_then(Value::as_str)
                .filter(|command| command.encode_utf16().count() <= 4096)
                .ok_or("Preset command must be a single line")?;
            if command.trim().is_empty() || command.contains(['\r', '\n']) {
                return Err("Preset command must be a single line".into());
            }
            text(preset.get("args").unwrap_or(&Value::Null), 4096)?;
            text(preset.get("cwd").unwrap_or(&Value::Null), 4096)?;
            text(preset.get("instructions").unwrap_or(&Value::Null), 20_000)?;
            text(preset.get("name").unwrap_or(&Value::Null), 100)?;
            if truthy(preset.get("hostId")) && !host_ids.contains(preset.get("hostId").unwrap()) {
                return Err("Preset host does not exist".into());
            }
            let profile = match preset.get("roeProfile") {
                None => String::new(),
                Some(Value::Null) => {
                    return Err("Invalid preset Rules of Engagement profile".into());
                }
                Some(profile) => profile
                    .as_str()
                    .filter(|profile| ["", "full", "gated", "provider-default"].contains(profile))
                    .ok_or("Invalid preset Rules of Engagement profile")?
                    .to_string(),
            };
            let _ = profile;
            if let Some(Value::Object(loop_breaker)) = preset.get("loopBreaker") {
                // A field that is present — even null — is checked: the
                // deployed `!== undefined` test fails for null.
                for (field, range) in [
                    ("threshold", 2i64..=20),
                    ("windowMinutes", 1..=120),
                    ("cooldownMinutes", 1..=1440),
                ] {
                    if let Some(value) = loop_breaker.get(field)
                        && !value.as_i64().is_some_and(|value| range.contains(&value))
                    {
                        return Err("Invalid repeated-failure policy".into());
                    }
                }
                for field in ["enabled", "autoInterrupt"] {
                    if let Some(value) = loop_breaker.get(field)
                        && !value.is_boolean()
                    {
                        return Err("Invalid repeated-failure policy".into());
                    }
                }
                let enabled = truthy(loop_breaker.get("enabled"));
                let auto_interrupt = truthy(loop_breaker.get("autoInterrupt"));
                if enabled
                    && (preset["provider"].as_str() != Some("claude")
                        || !truthy(preset.get("attentionHooks")))
                {
                    return Err("Repeated-failure detection requires Claude provider hooks".into());
                }
                if auto_interrupt && !enabled {
                    return Err("Automatic failure interrupt requires an enabled detector".into());
                }
            }
        }
        if let Some(cleanup) = object.get("cleanup").filter(|value| !value.is_null()) {
            let policies = cleanup
                .as_array()
                .filter(|policies| policies.len() <= 90)
                .ok_or("Invalid cleanup policies")?;
            let mut scopes = Vec::new();
            for policy in policies {
                let policy = policy
                    .as_object()
                    .ok_or("Cleanup policies need a unique host/provider")?;
                let host_id = policy.get("hostId");
                let provider = policy.get("provider").and_then(Value::as_str);
                let valid = host_ids.contains(host_id.unwrap_or(&Value::Null))
                    && provider.is_some_and(|provider| {
                        ["codex", "claude", "antigravity", "opencode"].contains(&provider)
                    })
                    && !scopes.contains(&format!(
                        "{}/{}",
                        host_id.and_then(Value::as_str).unwrap_or_default(),
                        provider.unwrap_or_default()
                    ))
                    && policy.get("enabled").is_some_and(Value::is_boolean)
                    && policy
                        .get("days")
                        .and_then(Value::as_i64)
                        .is_some_and(|days| (1..=36_500).contains(&days));
                if !valid {
                    return Err("Cleanup policies need a unique host/provider and an age between 1 and 36500 days".into());
                }
                scopes.push(format!(
                    "{}/{}",
                    host_id.and_then(Value::as_str).unwrap_or_default(),
                    provider.unwrap_or_default()
                ));
            }
        }
        if let Some(roe) = object.get("roe").filter(|value| !value.is_null()) {
            let roe = roe
                .as_object()
                .ok_or("Unsupported Rules of Engagement settings")?;
            if roe.get("version") != Some(&json!(1)) {
                return Err("Unsupported Rules of Engagement settings".into());
            }
            let defaults = roe
                .get("hostDefaults")
                .and_then(Value::as_object)
                .ok_or("Unsupported Rules of Engagement settings")?;
            for (host_id, profile) in defaults {
                if !host_ids.contains(&json!(host_id))
                    || !["full", "gated", "provider-default"]
                        .contains(&profile.as_str().unwrap_or_default())
                {
                    return Err("Invalid host Rules of Engagement profile".into());
                }
            }
        }
        if let Some(orders) = object.get("opOrders").filter(|value| !value.is_null()) {
            let orders = orders
                .as_array()
                .filter(|orders| orders.len() <= 50)
                .ok_or("Invalid OpOrders")?;
            let mut ids = Vec::new();
            let mut locations = Vec::new();
            for order in orders {
                let order = order.as_object().ok_or("Invalid OpOrder scope")?;
                if order.get("version") != Some(&json!(1)) {
                    return Err("Invalid OpOrder scope".into());
                }
                if !valid_id(order.get("id")) || ids.contains(&order["id"]) {
                    return Err("Invalid OpOrder scope".into());
                }
                ids.push(order["id"].clone());
                let host_id = order.get("hostId");
                if !host_ids.contains(host_id.unwrap_or(&Value::Null)) {
                    return Err("Invalid OpOrder scope".into());
                }
                let repository = order
                    .get("repository")
                    .and_then(Value::as_str)
                    .filter(|repository| {
                        repository.encode_utf16().count() <= 4096 && repository.starts_with('/')
                    })
                    .ok_or("Invalid OpOrder scope")?;
                let trimmed = repository.strip_suffix('/').unwrap_or(repository);
                let normalized = trimmed != "/"
                    && trimmed
                        .split('/')
                        .skip(1)
                        .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
                if !normalized {
                    return Err("Invalid OpOrder repository".into());
                }
                let location = format!(
                    "{}:{trimmed}",
                    host_id.and_then(Value::as_str).unwrap_or_default()
                );
                if locations.contains(&location) {
                    return Err("Only one OpOrder may own a host repository".into());
                }
                locations.push(location);
                // `text(order.instructions || '', 40000)`: falsy is the empty
                // string, truthy must be bounded text.
                if let Some(instructions) = order
                    .get("instructions")
                    .filter(|value| truthy(Some(value)))
                {
                    text(instructions, 40_000)?;
                }
                if let Some(overrides) = order.get("overrides").filter(|value| truthy(Some(value)))
                {
                    if !overrides.is_object() || overrides.as_array().is_some() {
                        return Err("Invalid OpOrder overrides".into());
                    }
                    for field in ["codex", "claude", "antigravity"] {
                        if let Some(value) =
                            overrides.get(field).filter(|value| truthy(Some(value)))
                        {
                            text(value, 20_000)?;
                        }
                    }
                }
                if let Some(servers) = order.get("mcp").filter(|value| !value.is_null()) {
                    let servers = servers
                        .as_array()
                        .filter(|servers| servers.len() <= 30)
                        .ok_or("Invalid OpOrder MCP servers")?;
                    let mut names = Vec::new();
                    for server in servers {
                        validate_deployed_mcp_server(server, &mut names)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// One deployed MCP server entry (config.cjs `validateSettings`): the
    /// name/transport shape, the providers/env/headers/args rules, and the
    /// transport-specific command and URL rules.
    fn validate_deployed_mcp_server(server: &Value, names: &mut Vec<Value>) -> Result<(), String> {
        let server = server.as_object().ok_or("Invalid OpOrder MCP server")?;
        let name = server.get("name").unwrap_or(&Value::Null);
        if !valid_id(Some(name)) || names.contains(name) {
            return Err("Invalid OpOrder MCP server".into());
        }
        names.push(name.clone());
        let transport = server.get("transport").and_then(Value::as_str);
        if transport != Some("stdio") && transport != Some("http") {
            return Err("Invalid OpOrder MCP server".into());
        }
        // `server.providers || [all four]`: absent or falsy means the default.
        if let Some(providers) = server.get("providers").filter(|value| truthy(Some(value))) {
            let providers = providers
                .as_array()
                .filter(|providers| !providers.is_empty())
                .ok_or("Invalid OpOrder MCP providers")?;
            let mut seen = Vec::new();
            for provider in providers {
                let provider = provider.as_str().unwrap_or_default();
                if !["codex", "claude", "antigravity", "opencode"].contains(&provider)
                    || seen.contains(&provider)
                {
                    return Err("Invalid OpOrder MCP providers".into());
                }
                seen.push(provider);
            }
        }
        // `server.env || []`: variable names, at most 30, unique.
        let mut env_count = 0;
        if let Some(env) = server.get("env").filter(|value| truthy(Some(value))) {
            let env = env
                .as_array()
                .filter(|env| env.len() <= 30)
                .ok_or("OpOrder MCP environment values must be variable names")?;
            let mut seen = Vec::new();
            for variable in env {
                let variable = variable.as_str().unwrap_or_default();
                if !valid_deployed_env_name(variable) || seen.contains(&variable) {
                    return Err("OpOrder MCP environment values must be variable names".into());
                }
                seen.push(variable);
                env_count += 1;
            }
        }
        // `server.headers || {}`: header names referencing env variables.
        let mut header_count = 0;
        if let Some(headers) = server.get("headers").filter(|value| truthy(Some(value))) {
            let headers = headers
                .as_object()
                .ok_or("OpOrder MCP headers must reference environment variables")?;
            for (header, variable) in headers {
                if !valid_deployed_header_name(header)
                    || !variable.as_str().is_some_and(valid_deployed_env_name)
                {
                    return Err("OpOrder MCP headers must reference environment variables".into());
                }
                header_count += 1;
            }
        }
        // `server.args || []`: at most 40 bounded strings without NUL.
        let mut arg_count = 0;
        if let Some(args) = server.get("args").filter(|value| truthy(Some(value))) {
            let args = args
                .as_array()
                .filter(|args| args.len() <= 40)
                .ok_or("Invalid OpOrder MCP arguments")?;
            for arg in args {
                let arg = arg
                    .as_str()
                    .filter(|arg| arg.encode_utf16().count() <= 500 && !arg.contains('\0'))
                    .ok_or("Invalid OpOrder MCP arguments")?;
                let _ = arg;
                arg_count += 1;
            }
        }
        // `text(server.command || '', 500)` and `text(server.url || '', 1000)`.
        let command = server.get("command").unwrap_or(&Value::Null);
        let url = server.get("url").unwrap_or(&Value::Null);
        if truthy(Some(command)) {
            text(command, 500)?;
        }
        if truthy(Some(url)) {
            text(url, 1000)?;
        }
        let command_empty = !truthy(Some(command));
        let url_empty = !truthy(Some(url));
        if transport == Some("stdio") {
            // stdio: a command, no URL, no headers.
            if command_empty || !url_empty || header_count != 0 {
                return Err("Invalid OpOrder MCP transport".into());
            }
            return Ok(());
        }
        // http: no command, no args, no env, and an HTTPS endpoint URL.
        if !command_empty || arg_count != 0 || env_count != 0 {
            return Err("Invalid OpOrder MCP transport".into());
        }
        let url = url.as_str().unwrap_or_default();
        // `/^https:\/\/[^\s@/]+(?:\/|$)/` plus the `new URL(url)` endpoint
        // rules: HTTPS only, no embedded credentials, query, or fragment.
        let prefix_ok = url.strip_prefix("https://").is_some_and(|rest| {
            let authority: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '@' && *c != '/')
                .collect();
            let remainder = &rest[authority.len()..];
            !authority.is_empty() && (remainder.is_empty() || remainder.starts_with('/'))
        });
        if !prefix_ok || url.contains('@') || url.contains('?') || url.contains('#') {
            if !prefix_ok {
                return Err("Invalid OpOrder MCP transport".into());
            }
            return Err(
                "OpOrder MCP URLs must be HTTPS endpoints without embedded credentials or query values"
                    .into(),
            );
        }
        Ok(())
    }

    /// The full load-time document check: the sections the deployed
    /// constructor validates, plus their shapes.
    pub fn validate_document(document: &Value) -> Result<(), String> {
        let object = document.as_object().ok_or("Invalid workspace")?;
        if !object.contains_key("settings") || !object.contains_key("workspace") {
            return Err("Invalid workspace".into());
        }
        validate_settings(object.get("settings").ok_or("Invalid configuration")?)?;
        validate_workspace(object.get("workspace").ok_or("Invalid workspace")?)?;
        if let Some(attention) = document.get("attention")
            && !attention.is_array()
        {
            return Err("Invalid attention state".into());
        }
        if let Some(cursors) = document.get("attentionCursors")
            && (!cursors.is_object() || cursors.as_array().is_some())
        {
            return Err("Invalid attention cursors".into());
        }
        if let Some(deleted) = document.get("deletedSessions") {
            let entries = deleted
                .as_array()
                .ok_or("Invalid deleted session history")?;
            if entries.len() > 10_000 {
                return Err("Invalid deleted session history".into());
            }
            for key in entries {
                text(key, 300)?;
            }
        }
        if let Some(cleanup) = document.get("cleanupState") {
            let cleanup = cleanup.as_object().ok_or("Invalid saved cleanup state")?;
            let last_runs = cleanup
                .get("lastRuns")
                .and_then(Value::as_object)
                .ok_or("Invalid saved cleanup state")?;
            let results = cleanup
                .get("results")
                .and_then(Value::as_array)
                .ok_or("Invalid saved cleanup state")?;
            for (key, at) in last_runs {
                let (host, provider) = key
                    .rsplit_once('/')
                    .ok_or("Invalid cleanup run timestamp")?;
                if !valid_id(Some(&json!(host)))
                    || !["codex", "claude", "antigravity", "opencode"].contains(&provider)
                {
                    return Err("Invalid cleanup run timestamp".into());
                }
                // Date.parse finiteness is approximated here: the deployed
                // writers only ever emit ISO timestamps, and the store's own
                // validation checks the full grammar.
                let at = at
                    .as_str()
                    .filter(|at| at.len() >= 10 && at.contains('T'))
                    .ok_or("Invalid cleanup run timestamp")?;
                let _ = at;
            }
            for result in results {
                let result = result.as_object().ok_or("Invalid saved cleanup result")?;
                if !valid_id(result.get("hostId"))
                    || !["codex", "claude", "antigravity", "opencode"]
                        .contains(&result["provider"].as_str().unwrap_or_default())
                    || ![
                        "deleted", "missing", "excluded", "changed", "unknown", "failed", "skipped",
                    ]
                    .contains(&result["status"].as_str().unwrap_or_default())
                    || !result.get("automatic").is_some_and(Value::is_boolean)
                {
                    return Err("Invalid saved cleanup result".into());
                }
                text(result.get("detail").unwrap_or(&Value::Null), 500)?;
            }
        }
        if let Some(units) = document.get("cachedUnits") {
            let units = units.as_object().ok_or("Invalid cached unit inventory")?;
            if units.len() > 30 {
                return Err("Invalid cached unit inventory".into());
            }
            for (host, entries) in units {
                if !valid_id(Some(&json!(host))) {
                    return Err("Invalid cached theater inventory".into());
                }
                let entries = entries
                    .as_array()
                    .filter(|entries| entries.len() <= 200)
                    .ok_or("Invalid cached theater inventory")?;
                let mut keys = Vec::new();
                for entry in entries {
                    let entry = entry.as_object().ok_or("Invalid cached unit")?;
                    let key = entry.get("key");
                    if !valid_session_pin(key.unwrap_or(&Value::Null))
                        || key
                            .and_then(Value::as_str)
                            .map(|key| key.split('/').next() != Some(host))
                            == Some(true)
                        || keys.contains(key.unwrap_or(&Value::Null))
                        || !["terminal", "codex", "claude", "antigravity", "opencode"]
                            .contains(&entry["provider"].as_str().unwrap_or_default())
                        || ![
                            "managed",
                            "external-tmux",
                            "unmanaged",
                            "conversation",
                            "background",
                        ]
                        .contains(&entry["kind"].as_str().unwrap_or_default())
                    {
                        return Err("Invalid cached unit".into());
                    }
                    keys.push(key.cloned().unwrap_or(Value::Null));
                    let id = entry
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| id.encode_utf16().count() <= 200)
                        .ok_or("Invalid cached unit")?;
                    if key
                        .and_then(Value::as_str)
                        .map(|key| !key.ends_with(&format!(":{id}")))
                        == Some(true)
                    {
                        return Err("Cached unit identity changed".into());
                    }
                    // The deployed loader coerces these with `value || ''`.
                    for (field, max) in [("title", 150), ("cwd", 500), ("state", 40)] {
                        if let Some(value) = entry.get(field).filter(|value| truthy(Some(value))) {
                            text(value, max)?;
                        }
                    }
                }
            }
        }
        if let Some(exercises) = document.get("exercises")
            && !exercises.is_array()
        {
            return Err("Invalid exercises".into());
        }
        if let Some(resolved) = document.get("flashResolved")
            && !resolved.is_array()
        {
            return Err("Invalid flash resolved history".into());
        }
        if let Some(loop_state) = document.get("loopState")
            && (!loop_state.is_object() || loop_state.as_array().is_some())
        {
            return Err("Invalid loop state".into());
        }
        if let Some(conflicts) = document.get("opOrderConflicts")
            && (!conflicts.is_object() || conflicts.as_array().is_some())
        {
            return Err("Invalid OpOrder conflicts".into());
        }
        Ok(())
    }
}
