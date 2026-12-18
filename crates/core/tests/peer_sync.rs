//! Acceptance evidence for trusted desktop peer sync (sub-issue #105): pairing
//! and revocation, wire exchange of the shared fleet configuration, conflict
//! resolution, deletion records, offline reconciliation, explicit Pull open
//! tabs, restart durability, and loading an upgraded (deployed Electron)
//! installation's saved state.
//!
//! These are service-level tests: they drive the real `PeerSync` transport over
//! a loopback WebSocket between two isolated installs and assert on the
//! workspace store each one converges to. The pure reconciliation semantics
//! (merge, conflict, tombstones, projection) are covered separately by the
//! `peer_state` unit tests.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use agentc2_core::{peer_sync::PeerSync, workspace_store::WorkspaceStore};
use serde_json::{Value, json};

/// One isolated desktop installation: its own workspace store and peer-sync
/// state directory, exactly as a real install has its own user-data folder.
struct Node {
    // Held only so the temporary directory outlives the store and service.
    #[allow(dead_code)]
    dir: tempfile::TempDir,
    store: Arc<WorkspaceStore>,
    sync: PeerSync,
}

impl Node {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(
            WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open workspace store"),
        );
        let sync = PeerSync::open(dir.path(), Arc::clone(&store)).expect("open peer sync");
        Node { dir, store, sync }
    }

    async fn enable(&self, name: &str) -> Value {
        self.sync
            .configure(&json!({
                "enabled": true,
                "bindAddress": "127.0.0.1",
                "port": 0,
                "deviceName": name,
            }))
            .await
            .expect("configure peer sync")
    }

    fn id(&self) -> String {
        self.sync.status()["id"]
            .as_str()
            .expect("peer id")
            .to_owned()
    }

    /// Poll `check` until it holds or the timeout expires, yielding to the
    /// runtime so the reconciliation and connection tasks can run.
    async fn wait_for<F>(&self, mut check: F, timeout: Duration) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if check() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// Pair `from` with `to` using a fresh pairing code and wait until `to` reports
/// `from` as a connected peer.
async fn pair(from: &Node, to: &Node) -> String {
    let pairing = from.sync.pair().expect("pair");
    let code = pairing["code"].as_str().expect("pairing code");
    let url = pairing["url"].as_str().expect("pairing url");
    to.sync.connect(url, code).await.expect("connect");
    let from_id = from.id();
    assert!(
        to.wait_for(
            || to.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == from_id && peer["connected"] == true),
            Duration::from_secs(5)
        )
        .await,
        "the paired peer never connected"
    );
    from_id
}

/// Add a uniquely-identified shared host to a node's settings, mirroring the
/// deployed host shape so the store validators accept it.
fn add_shared_host(node: &Node, id: &str) {
    let mut settings = node
        .store
        .document()
        .expect("document")
        .get("settings")
        .cloned()
        .expect("settings");
    settings["hosts"]
        .as_array_mut()
        .expect("hosts")
        .push(json!({
            "id": id,
            "name": format!("Shared {id}"),
            "target": format!("{id}.invalid"),
            "port": 22,
            "enabled": true,
        }));
    node.store.save_settings(&settings).expect("save settings");
}

fn hosts_of(document: &Value) -> Vec<Value> {
    document
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn has_host(node: &Node, id: &str) -> bool {
    node.store.document().ok().is_some_and(|document| {
        hosts_of(&document)
            .iter()
            .any(|host| host.get("id").and_then(Value::as_str) == Some(id))
    })
}

fn has_deleted_session(node: &Node, key: &str) -> bool {
    node.store.document().ok().is_some_and(|document| {
        document
            .get("deletedSessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|value| value.as_str() == Some(key))
    })
}

#[tokio::test]
async fn pairs_and_exchanges_shared_configuration() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // A local edit on one install must reach the other over the wire.
    add_shared_host(&a, "synced-host");
    assert!(
        b.wait_for(|| has_host(&b, "synced-host"), Duration::from_secs(8))
            .await,
        "the shared host never reached the paired peer"
    );

    // Both directions: a change on B must reach A as well.
    add_shared_host(&b, "reverse-host");
    assert!(
        a.wait_for(|| has_host(&a, "reverse-host"), Duration::from_secs(8))
            .await,
        "the reverse shared host never reached the peer"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn offline_edit_reconciles_on_reconnect() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // Take B offline: disabling stops its listener and connections but keeps
    // the trust store and the recorded revisions, exactly as the deployed sync
    // does when a desktop drops off the LAN.
    b.sync
        .configure(&json!({
            "enabled": false, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "beta",
        }))
        .await
        .expect("disable beta");
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|peer| peer["connected"] == false),
            Duration::from_secs(5)
        )
        .await,
        "beta did not drop its connections"
    );

    // While B is offline, A records a local revision.
    add_shared_host(&a, "while-offline");

    // Bringing B back up reconnects it to A and reconciles the missed state.
    b.enable("beta").await;
    assert!(
        b.wait_for(|| has_host(&b, "while-offline"), Duration::from_secs(10))
            .await,
        "the offline revision never reconciled on reconnect"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn revoked_peer_is_dropped_and_disconnected() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;
    // B dialed A, so A's trust store holds B's identity; revoke that one.
    let b_id = b.id();

    let status = a.sync.revoke(&b_id).expect("revoke");
    assert!(
        status["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|peer| peer["id"] != b_id),
        "the revoked peer is still listed"
    );
    // Revoking from B's side removes A from B's trust store too.
    let a_id = a.id();
    b.sync.revoke(&a_id).expect("revoke from beta");
    assert!(
        b.sync.status()["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|peer| peer["id"] != a_id),
        "beta still trusts alpha after revoking"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn restart_reconciles_without_losing_peers_or_data() {
    let dir = tempfile::tempdir().expect("temp dir");
    // First run: configure and pair with a second install so the persisted
    // trust store gains exactly one peer.
    let a_store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    let a = PeerSync::open(dir.path(), Arc::clone(&a_store)).expect("open sync");
    a.configure(&json!({
        "enabled": true, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "alpha",
    }))
    .await
    .expect("configure");
    let id_before = a.status()["id"].as_str().expect("id").to_owned();

    let helper = Node::new();
    helper.enable("helper").await;
    let pairing = a.pair().expect("pair");
    helper
        .sync
        .connect(
            pairing["url"].as_str().expect("url"),
            pairing["code"].as_str().expect("code"),
        )
        .await
        .expect("connect");
    let helper_id = helper.id();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while a.status()["peers"].as_array().map(|p| p.len()).unwrap_or(0) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the peer was never established"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    a.close();
    helper.sync.close();

    // Restart: reload the persisted peer-sync directory. A fresh workspace
    // store stands in for the freshly launched application; the peer-sync
    // state must come back intact — same identity, one peer, no duplication.
    let fresh = tempfile::tempdir().expect("fresh dir");
    let reopened_store =
        Arc::new(WorkspaceStore::open(&fresh.path().join("workspace.json")).expect("reopen store"));
    let reopened = PeerSync::open(dir.path(), Arc::clone(&reopened_store)).expect("reopen sync");
    let status = reopened.status();
    assert_eq!(
        status["id"].as_str(),
        Some(id_before.as_str()),
        "the identity changed across a restart"
    );
    assert_eq!(status["deviceName"].as_str(), Some("alpha"));
    let peers = status["peers"].as_array().expect("peers");
    assert_eq!(peers.len(), 1, "peers duplicated or lost across restart");
    assert_eq!(peers[0]["id"].as_str(), Some(helper_id.as_str()));
    reopened.close();
}

/// F2 regression: an already-applied remote value must keep the peer's
/// revision across a restart. The old code updated only the in-memory
/// `previous` after an apply, so on restart the applied remote value was
/// re-captured as a newer *local* revision and could beat a legitimate offline
/// edit. The applied baseline is now recoverable from `peer-sync.json`, so the
/// restart re-records nothing and the record keeps the original peer.
#[tokio::test]
async fn applied_remote_value_survives_restart_as_the_peers_revision() {
    let dir_a = tempfile::tempdir().expect("a dir");
    let dir_b = tempfile::tempdir().expect("b dir");
    let a_store =
        Arc::new(WorkspaceStore::open(&dir_a.path().join("workspace.json")).expect("a store"));
    let a = PeerSync::open(dir_a.path(), Arc::clone(&a_store)).expect("a sync");
    a.configure(&json!({
        "enabled": true, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "alpha",
    }))
    .await
    .expect("configure a");
    let a_id = a.status()["id"].as_str().expect("a id").to_owned();

    let b_store =
        Arc::new(WorkspaceStore::open(&dir_b.path().join("workspace.json")).expect("b store"));
    let b = PeerSync::open(dir_b.path(), Arc::clone(&b_store)).expect("b sync");
    b.configure(&json!({
        "enabled": true, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "beta",
    }))
    .await
    .expect("configure b");

    // Pair B with A and wait for the connection.
    let pairing = a.pair().expect("pair");
    b.connect(
        pairing["url"].as_str().expect("url"),
        pairing["code"].as_str().expect("code"),
    )
    .await
    .expect("connect");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !b.status()["peers"]
        .as_array()
        .map(|peers| {
            peers
                .iter()
                .any(|peer| peer["id"] == a_id.as_str() && peer["connected"] == true)
        })
        .unwrap_or(false)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the paired peer never connected"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // A adds a shared host; B applies it over the wire.
    let mut settings = a_store
        .document()
        .expect("a document")
        .get("settings")
        .cloned()
        .expect("a settings");
    settings["hosts"]
        .as_array_mut()
        .expect("a hosts")
        .push(json!({
            "id": "f2-host", "name": "F2 host", "target": "f2-host.invalid",
            "port": 22, "enabled": true,
        }));
    a_store.save_settings(&settings).expect("save a settings");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !b_store
        .document()
        .expect("b document")
        .get("settings")
        .and_then(|settings| settings.get("hosts"))
        .and_then(Value::as_array)
        .map(|hosts| {
            hosts
                .iter()
                .any(|host| host.get("id").and_then(Value::as_str) == Some("f2-host"))
        })
        .unwrap_or(false)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the remote host never reached B"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // A normal application restart: reopen the same workspace and peer-sync
    // directories. The reconciler window below is exactly where the old code
    // re-recorded the applied remote value as a newer local revision. The first
    // store and service are dropped first so the workspace lock is released.
    b.close();
    drop(b);
    drop(b_store);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let b_store_2 =
        Arc::new(WorkspaceStore::open(&dir_b.path().join("workspace.json")).expect("b store 2"));
    let b_2 = PeerSync::open(dir_b.path(), Arc::clone(&b_store_2)).expect("b sync 2");
    b_2.configure(&json!({
        "enabled": true, "bindAddress": "127.0.0.1", "port": 0, "deviceName": "beta",
    }))
    .await
    .expect("configure b 2");
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(dir_b.path().join("peer-sync.json")).expect("read peer-sync"),
    )
    .expect("parse peer-sync");
    let key = serde_json::to_string(&["host", "f2-host"]).expect("record key");
    let record = saved["records"]
        .get(&key)
        .unwrap_or_else(|| panic!("the f2-host record vanished: {saved}"));
    assert_eq!(
        record["peer"].as_str(),
        Some(a_id.as_str()),
        "an already-applied remote value was re-recorded as a newer local revision after restart"
    );

    a.close();
    b_2.close();
}

/// F4 regression: a single-use pairing invitation admits exactly one of two
/// concurrent handshakes. The old listener sent its proof before consuming the
/// invitation, so two desktops presenting the same code could both attach (and
/// both slip past the fleet cap). The invitation is now consumed atomically and
/// the trust update is durable before the proof goes out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_use_invitation_admits_exactly_one_concurrent_handshake() {
    let listener = Node::new();
    listener.enable("listener").await;
    let initiator_one = Node::new();
    initiator_one.enable("initiator-one").await;
    let initiator_two = Node::new();
    initiator_two.enable("initiator-two").await;

    let pairing = listener.sync.pair().expect("pair");
    let url = pairing["url"].as_str().expect("url").to_owned();
    let code = pairing["code"].as_str().expect("code").to_owned();

    // Both initiators present the same single-use invitation at the same time.
    let (first, second) = tokio::join!(
        initiator_one.sync.connect(&url, &code),
        initiator_two.sync.connect(&url, &code),
    );
    let admitted = [first, second]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(
        admitted, 1,
        "a single-use invitation admitted more than one handshake"
    );

    // The listener paired exactly one desktop, and it is durable.
    assert!(
        listener
            .wait_for(
                || listener.sync.status()["peers"]
                    .as_array()
                    .map(|peers| peers.len() == 1)
                    .unwrap_or(false),
                Duration::from_secs(5)
            )
            .await,
        "the listener did not end up with exactly one paired peer"
    );

    listener.sync.close();
    initiator_one.sync.close();
    initiator_two.sync.close();
}

/// F4 regression: a trust file that cannot be read (here, a directory where
/// `peer-sync.json` belongs) must surface as an error. The old `load` swallowed
/// every read failure into "fresh", silently discarding the persisted identity,
/// trust store, and revision records.
#[test]
fn an_unreadable_trust_file_is_not_silently_treated_as_fresh() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    std::fs::create_dir(dir.path().join("peer-sync.json")).expect("make dir");
    let result = PeerSync::open(dir.path(), store);
    assert!(
        result.is_err(),
        "an unreadable trust file was silently treated as a fresh install"
    );
}

/// F4 regression: a saved configuration pointing at a public bind address is
/// rejected before the listener binds, so a tampered or corrupted
/// `peer-sync.json` cannot make the service listen on a non-private interface.
#[tokio::test]
async fn a_public_bind_address_in_the_saved_config_is_rejected_before_binding() {
    let dir = tempfile::tempdir().expect("temp dir");
    let saved = serde_json::json!({
        "version": 1,
        "id": "abababababababababababababababab",
        "config": {
            "enabled": true,
            "bindAddress": "8.8.8.8",
            "port": 43128,
            "deviceName": "Rogue"
        },
        "peers": {},
        "records": {},
        "clock": 0
    });
    std::fs::write(
        dir.path().join("peer-sync.json"),
        serde_json::to_vec_pretty(&saved).expect("serialise saved state"),
    )
    .expect("write saved state");
    let store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    let sync = PeerSync::open(dir.path(), store).expect("open sync");
    let result = sync.start().await;
    assert!(
        result.is_err(),
        "a saved config with a public bind address was allowed to bind"
    );
    sync.close();
}

#[tokio::test]
async fn loads_an_upgraded_deployed_installation() {
    // A peer-sync.json written by the deployed Electron build carries the same
    // shape this Rust service persists. An upgraded install must load it: the
    // identity, the trust store, and the revision records all survive.
    let dir = tempfile::tempdir().expect("temp dir");
    let peer_id = "ab".repeat(16);
    let peer_secret = "cd".repeat(32);
    let saved = json!({
        "version": 1,
        "id": peer_id,
        "config": {
            "enabled": false,
            "bindAddress": "127.0.0.1",
            "port": 43128,
            "deviceName": "Upgraded install",
        },
        "peers": {
            "ef".repeat(16): { "name": "Deployed peer", "secret": peer_secret, "url": "" },
        },
        "records": {},
        "clock": 0,
    });
    std::fs::write(dir.path().join("peer-sync.json"), saved.to_string())
        .expect("write saved state");

    let store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    let sync = PeerSync::open(dir.path(), store).expect("load upgraded state");
    let status = sync.status();
    assert_eq!(status["id"].as_str(), Some(peer_id.as_str()));
    assert_eq!(status["deviceName"].as_str(), Some("Upgraded install"));
    let peers = status["peers"].as_array().expect("peers");
    assert_eq!(peers.len(), 1);
    let peer_id_2 = "ef".repeat(16);
    assert_eq!(peers[0]["id"].as_str(), Some(peer_id_2.as_str()));
    assert_eq!(peers[0]["name"].as_str(), Some("Deployed peer"));
    sync.close();
}

#[tokio::test]
async fn pull_tabs_replaces_local_tabs_with_the_peers_remote_ones() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // B needs a remote host for the pulled tab to reference; B only adopts
    // tabs whose host is one of its own non-local hosts.
    add_shared_host(&b, "pullhost");

    // A opens a remote session tab. Tabs are not shared records, so they
    // travel inside the snapshot: a record change makes A broadcast them.
    let mut workspace = a
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    workspace["tabs"] = json!(["pullhost/tmux:unit1"]);
    a.store.save_workspace(&workspace).expect("save workspace");
    add_shared_host(&a, "pull-trigger");

    // Wait until B has seen A's tab in the peer's reported remote tabs.
    let a_id = a.id();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id
                    && peer["remoteTabs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|tab| tab == "pullhost/tmux:unit1")),
            Duration::from_secs(8),
        )
        .await,
        "beta never saw alpha's remote tab"
    );

    // The explicit pull replaces beta's open tabs with alpha's remote ones
    // and selects the first, exactly as the deployed pullTabs does.
    let pulled = b.sync.pull_tabs(&a_id).expect("pull tabs");
    assert_eq!(pulled["tabs"], json!(["pullhost/tmux:unit1"]));
    assert_eq!(pulled["selectedKey"], json!("pullhost/tmux:unit1"));
    let document = b.store.document().expect("document");
    assert_eq!(
        document
            .get("workspace")
            .and_then(|workspace| workspace.get("tabs")),
        Some(&json!(["pullhost/tmux:unit1"])),
        "the pulled tabs did not reach the workspace store"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn pull_requires_a_live_connection_not_a_stale_snapshot() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;
    add_shared_host(&b, "pullhost");

    let mut workspace = a
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    workspace["tabs"] = json!(["pullhost/tmux:unit1"]);
    a.store.save_workspace(&workspace).expect("save workspace");
    add_shared_host(&a, "pull-trigger");
    let a_id = a.id();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| {
                    peer["id"] == a_id
                        && peer["remoteTabs"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|tab| tab == "pullhost/tmux:unit1")
                }),
            Duration::from_secs(8),
        )
        .await,
        "beta never saw alpha's remote tab"
    );

    // The last received list outlives the connection. Pulling it while alpha
    // is offline would replace beta's open tabs with a stale snapshot, so the
    // service refuses instead of trusting the panel to hide the button.
    a.sync.close();
    assert!(
        b.wait_for(
            || !b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id && peer["connected"] == true),
            Duration::from_secs(8)
        )
        .await,
        "beta still reports alpha as connected"
    );
    let error = b
        .sync
        .pull_tabs(&a_id)
        .expect_err("offline pull must be refused");
    assert!(
        error.contains("Connect this desktop"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn a_reconnected_peer_must_send_a_fresh_view_before_its_tabs_can_be_pulled() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;
    add_shared_host(&b, "pullhost");
    let mut workspace = a
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    workspace["tabs"] = json!(["pullhost/tmux:unit1"]);
    a.store.save_workspace(&workspace).expect("save workspace");
    add_shared_host(&a, "pull-trigger");
    let a_id = a.id();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| {
                    peer["id"] == a_id
                        && peer["remoteTabs"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|tab| tab == "pullhost/tmux:unit1")
                }),
            Duration::from_secs(8),
        )
        .await,
        "beta never saw alpha's remote tab"
    );
    let before = b.store.document().expect("document")["workspace"]["tabs"].clone();

    // Drop the connection, then let the two reconnect. A reconnect registers its
    // handler before the first frame, so the view from the old connection is
    // still the only one beta has. Pulling it would adopt stale tabs.
    a.sync.close();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|peer| peer["connected"] != true),
            Duration::from_secs(8)
        )
        .await,
        "beta still reported alpha as connected"
    );
    let error = b
        .sync
        .pull_tabs(&a_id)
        .expect_err("pull without a live view must be refused");
    assert!(
        error.contains("Connect this desktop"),
        "unexpected error: {error}"
    );
    assert_eq!(
        b.store.document().expect("document")["workspace"]["tabs"],
        before,
        "a refused pull must leave the open tabs untouched"
    );
}

#[tokio::test]
async fn pull_leaves_an_unrelated_callsign_untouched() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // beta needs the remote host so it will adopt the pulled tab.
    add_shared_host(&b, "pullhost");

    // An unrelated situation callsign for the session the pull is about to
    // select. A narrow pull writes only the tab and selection fields, so this
    // callsign must survive untouched (issue #105 review r2 F2).
    let mut workspace = b
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    workspace["situation"]["callsigns"] = json!({ "pullhost/tmux:unit1": "42" });
    b.store.save_workspace(&workspace).expect("save workspace");

    // alpha opens the remote session tab; a record change broadcasts the view.
    let mut a_workspace = a
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    a_workspace["tabs"] = json!(["pullhost/tmux:unit1"]);
    a.store
        .save_workspace(&a_workspace)
        .expect("save workspace");
    add_shared_host(&a, "pull-trigger");

    let a_id = a.id();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id
                    && peer["remoteTabs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|tab| tab == "pullhost/tmux:unit1")),
            Duration::from_secs(8),
        )
        .await,
        "beta never saw alpha's remote tab"
    );

    let pulled = b.sync.pull_tabs(&a_id).expect("pull tabs");
    assert_eq!(pulled["tabs"], json!(["pullhost/tmux:unit1"]));

    let document = b.store.document().expect("document");
    let ws = document.get("workspace").expect("workspace");
    assert_eq!(
        ws.get("tabs"),
        Some(&json!(["pullhost/tmux:unit1"])),
        "the pulled tab did not reach the workspace store"
    );
    assert_eq!(
        ws.pointer("/situation/callsigns"),
        Some(&json!({ "pullhost/tmux:unit1": "42" })),
        "the pull clobbered an unrelated callsign"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn concurrent_distinct_records_survive_the_merge() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // Both installs record a distinct shared host back to back, so the two
    // record sets are in flight together. The merge must accumulate both
    // instead of letting one install overwrite the other (issue #105 review
    // r2 F2).
    add_shared_host(&a, "merge-alpha");
    add_shared_host(&b, "merge-beta");

    // A tombstone is a record too: beta forgets a session, and that deletion
    // must survive the merge rather than be clobbered by a concurrent record
    // install.
    b.store
        .forget_sessions(&["merge-beta/tmux:unit1".to_owned()])
        .expect("forget session");
    const TOMBSTONE: &str = "merge-beta/tmux:unit1";

    assert!(
        a.wait_for(
            || has_host(&a, "merge-alpha")
                && has_host(&a, "merge-beta")
                && has_deleted_session(&a, TOMBSTONE),
            Duration::from_secs(8),
        )
        .await,
        "alpha never converged both distinct records and the tombstone"
    );
    assert!(
        b.wait_for(
            || has_host(&b, "merge-alpha")
                && has_host(&b, "merge-beta")
                && has_deleted_session(&b, TOMBSTONE),
            Duration::from_secs(8),
        )
        .await,
        "beta never converged both distinct records and the tombstone"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn a_tab_only_change_reaches_the_peers_view_without_a_record_change() {
    // Tabs are not shared records: opening one moves no record, so the old
    // code never pushed anything and the peer's Pull view stayed stale. The
    // deployed `broadcastViews` hook exists for exactly this case; the
    // reconciler now checks the shared tab list too.
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    let mut workspace = a
        .store
        .document()
        .expect("document")
        .get("workspace")
        .cloned()
        .expect("workspace");
    workspace["tabs"] = json!(["viewhost/tmux:unit1"]);
    a.store.save_workspace(&workspace).expect("save workspace");

    let a_id = a.id();
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id
                    && peer["remoteTabs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|tab| tab == "viewhost/tmux:unit1")),
            Duration::from_secs(8),
        )
        .await,
        "beta never saw alpha's tab-only change"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test]
async fn an_acknowledgement_only_projection_is_installed_on_peers() {
    // An acknowledgement moves only `attention`, never settings/workspace/
    // deletedSessions. The old change check omitted `attention`, so an
    // ack-only projection was skipped and the ack never reached the peer's
    // document.
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;

    let attention = json!([
        { "id": "alert-a", "sessionKey": "ackhost/tmux:unit1", "signature": "hook:stable", "acknowledged": false }
    ]);
    for node in [&a, &b] {
        node.store
            .commit_transaction(|document| {
                document["attention"] = attention.clone();
                Ok(())
            })
            .expect("seed attention");
    }

    pair(&a, &b).await;

    // Alpha acknowledges the alert locally; the only projection difference
    // on beta is the acknowledgement flag.
    a.store
        .commit_transaction(|document| {
            document["attention"][0]["acknowledged"] = json!(true);
            Ok(())
        })
        .expect("ack locally");

    assert!(
        b.wait_for(
            || b.store
                .document()
                .expect("document")
                .get("attention")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(|item| item.get("acknowledged"))
                .and_then(Value::as_bool)
                == Some(true),
            Duration::from_secs(8),
        )
        .await,
        "beta never installed alpha's acknowledgement"
    );

    a.sync.close();
    b.sync.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_keeps_one_in_flight_dial_per_peer() {
    // A peer whose address accepts TCP but never answers keeps a dial pending
    // until the auth timeout. The reconciler ticks once a second; without a
    // bounded dial slot it stacked a fresh dial on the pending one every
    // tick. One deadline-bounded dial per peer is the contract.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind blackhole");
    let blackhole_url = format!(
        "ws://{}/peer-sync",
        listener.local_addr().expect("blackhole address")
    );
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        // Hold every accepted connection open; never send a byte.
        let mut held = Vec::new();
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            held.push(socket);
        }
    });

    let dir = tempfile::tempdir().expect("temp dir");
    let saved = json!({
        "version": 1,
        "id": "ab".repeat(16),
        "config": {
            "enabled": false,
            "bindAddress": "127.0.0.1",
            "port": 0,
            "deviceName": "Dial tracker",
        },
        "peers": {
            "ef".repeat(16): { "name": "Black hole", "secret": "cd".repeat(32), "url": blackhole_url },
        },
        "records": {},
        "clock": 0,
    });
    std::fs::write(dir.path().join("peer-sync.json"), saved.to_string())
        .expect("write saved state");
    let store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    let sync = PeerSync::open(dir.path(), store).expect("load saved state");
    sync.configure(&json!({
        "enabled": true,
        "bindAddress": "127.0.0.1",
        "port": 0,
        "deviceName": "Dial tracker",
    }))
    .await
    .expect("configure");

    // Over four seconds the reconciler ticks four times; an unbounded
    // reconnect would stack four dials on the same pending peer.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let dials = accepted.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        dials, 1,
        "reconnect stacked {dials} dials on one pending peer"
    );

    sync.close();
}

/// Issue #105 review finding 3, service-level regression: a projection that
/// would disable a host an active session depends on is deferred (surfaced as
/// `deferredApply`, never installed), and installs once the guard releases.
/// This is the defer-then-release/apply lifecycle the desktop's apply guard
/// relies on; the guard's own ownership policy is unit-tested in the desktop
/// crate's `peer_guard`.
#[tokio::test]
async fn a_guard_defers_a_protected_host_change_until_released() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // B shares a host that A's guard protects while it is held.
    add_shared_host(&b, "guard-target");
    assert!(
        a.wait_for(
            || hosts_of(&a.store.document().expect("document"))
                .iter()
                .any(|host| host["id"] == "guard-target"),
            Duration::from_secs(10)
        )
        .await,
        "the shared host never reached alpha"
    );

    // The guard defers every projection while the host is "in active use" —
    // the same Err-defers/Ok-applies contract the desktop guard implements.
    let protected = Arc::new(Mutex::new(true));
    a.sync.set_apply_guard(Some(Arc::new({
        let protected = Arc::clone(&protected);
        move |_current: &Value, _projected: &Value| {
            if *protected.lock().expect("guard state") {
                Err("host 'guard-target' is used by an active session".to_owned())
            } else {
                Ok(())
            }
        }
    })));

    // B disables the host: the projection reaches A but must not install.
    let mut settings = b
        .store
        .document()
        .expect("document")
        .get("settings")
        .cloned()
        .expect("settings");
    settings["hosts"]
        .as_array_mut()
        .expect("hosts")
        .iter_mut()
        .find(|host| host["id"] == "guard-target")
        .expect("the shared host")["enabled"] = json!(false);
    b.store.save_settings(&settings).expect("save settings");

    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_string(),
            Duration::from_secs(10)
        )
        .await,
        "the deferred projection never surfaced in the status"
    );
    let still_enabled = hosts_of(&a.store.document().expect("document"))
        .into_iter()
        .find(|host| host["id"] == "guard-target")
        .expect("the host must not be projected out while deferred")["enabled"]
        .as_bool()
        .expect("enabled flag");
    assert!(still_enabled, "a deferred projection must not install");

    // Release the guard: the next reconcile tick installs the projection and
    // clears the deferral.
    *protected.lock().expect("guard state") = false;
    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_null(),
            Duration::from_secs(10)
        )
        .await,
        "the deferral never cleared after release"
    );
    let applied = hosts_of(&a.store.document().expect("document"))
        .into_iter()
        .find(|host| host["id"] == "guard-target")
        .expect("the host")["enabled"]
        .as_bool()
        .expect("enabled flag");
    assert!(!applied, "the released projection never installed");
}

/// Issue #105 review (r2) regression: the apply guard must validate the
/// projection the commit transaction actually installs, not the pre-
/// transaction hint. A local save landing after the hint changes the staged
/// candidate and the re-captured record set, so the projection that would
/// install differs from the hint the guard was first consulted with. The
/// in-transaction guard must see the recomputed projection and defer; the
/// commit admission check must run at the install point inside the
/// transaction. This test fails on the hint-only guard: the late host would
/// install without ever being deferred.
#[tokio::test]
async fn the_guard_validates_the_projection_the_transaction_installs() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // B shares a host; A receives it, then B disables it to drive a reconcile.
    add_shared_host(&b, "remote-host");
    assert!(
        a.wait_for(
            || hosts_of(&a.store.document().expect("document"))
                .iter()
                .any(|host| host["id"] == "remote-host"),
            Duration::from_secs(10)
        )
        .await,
        "the shared host never reached alpha"
    );

    // The guard records every projected host set it is consulted with. On its
    // first call it lands a local save — the "save after the hint" — so the
    // transaction's re-captured projection carries a host the hint projection
    // never had. While not released, the guard defers any projection carrying
    // that late host.
    let late_host = "late-local-host";
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let injected = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let store = Arc::clone(&a.store);
    a.sync.set_apply_guard(Some(Arc::new({
        let seen = Arc::clone(&seen);
        let injected = Arc::clone(&injected);
        let release = Arc::clone(&release);
        let store = Arc::clone(&store);
        let late_host = late_host.to_owned();
        move |current: &Value, projected: &Value| {
            let hosts: Vec<String> = projected
                .get("hosts")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|host| {
                            host.get("id").and_then(Value::as_str).map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            seen.lock().expect("seen calls").push(hosts.clone());
            if !injected.swap(true, Ordering::SeqCst) {
                // Land the local save mid-reconcile: the transaction
                // re-captures it and re-projects on the staged candidate, so
                // the projection that would install differs from the hint.
                let mut settings = current.clone();
                settings["hosts"]
                    .as_array_mut()
                    .expect("hosts")
                    .push(json!({
                        "id": late_host,
                        "name": "Late local",
                        "target": "late.invalid",
                        "port": 22,
                        "enabled": true,
                    }));
                store
                    .save_settings(&settings)
                    .expect("inject the late save");
            }
            if !release.load(Ordering::SeqCst) && hosts.contains(&late_host) {
                Err(format!(
                    "the late local edit '{late_host}' must not install yet"
                ))
            } else {
                Ok(())
            }
        }
    })));
    // The admission check counts how many times it runs at the install point
    // inside the transaction (the hint stage never calls it).
    let admissions = Arc::new(AtomicUsize::new(0));
    let admissions_count = Arc::clone(&admissions);
    a.sync.set_commit_admission(Some(Arc::new(move || {
        admissions_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })));

    // B disables the shared host. A's hint projection disables it; the
    // transaction would install a projection that also carries the late
    // local host the hint never saw.
    let mut settings = b
        .store
        .document()
        .expect("document")
        .get("settings")
        .cloned()
        .expect("settings");
    settings["hosts"]
        .as_array_mut()
        .expect("hosts")
        .iter_mut()
        .find(|host| host["id"] == "remote-host")
        .expect("the shared host")["enabled"] = json!(false);
    b.store.save_settings(&settings).expect("save settings");

    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_string(),
            Duration::from_secs(10)
        )
        .await,
        "the recomputed projection was never deferred"
    );
    {
        let seen = seen.lock().expect("seen calls");
        assert!(
            seen.len() >= 2,
            "the guard was consulted only with the hint projection"
        );
        assert!(
            !seen[0].iter().any(|id| id == late_host),
            "the first consultation already saw the late host"
        );
        assert!(
            seen[1].iter().any(|id| id == late_host),
            "the guard never saw the projection the transaction recomputed"
        );
    }
    assert!(
        admissions.load(Ordering::SeqCst) >= 1,
        "the commit admission never ran at the install point"
    );
    // The late host is in the document because the injected local save put
    // it there — that is a legitimate local edit, not the projection. What
    // the deferral must prove: the projection's disable did NOT install, so
    // the shared host is still enabled on this node.
    let remote = hosts_of(&a.store.document().expect("document"))
        .into_iter()
        .find(|host| host["id"] == "remote-host")
        .expect("the shared host");
    assert_eq!(
        remote["enabled"].as_bool(),
        Some(true),
        "the deferred projection installed its disable"
    );

    // Release: the next reconcile installs the recomputed projection.
    release.store(true, Ordering::SeqCst);
    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_null(),
            Duration::from_secs(10)
        )
        .await,
        "the deferral never cleared after release"
    );
    let hosts = hosts_of(&a.store.document().expect("document"));
    let installed: Vec<String> = hosts
        .iter()
        .filter_map(|host| host.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert!(
        installed.iter().any(|id| id == late_host),
        "the released projection never installed the late host"
    );
    let remote = hosts
        .iter()
        .find(|host| host["id"] == "remote-host")
        .expect("the shared host");
    assert_eq!(
        remote["enabled"].as_bool(),
        Some(false),
        "the recomputed disable never installed"
    );
}

/// Issue #105 review r2 (F4) regression: the commit-admission fence defers a
/// projection commit when the admission check fails — the same fail-closed
/// path the desktop uses when the cleanup runtime lock is contended — and
/// retries once it clears, without blocking or corrupting the workspace
/// commit. The admission runs inside the store transaction right before a
/// projection installs, so a rejection aborts with nothing written.
#[tokio::test]
async fn a_failing_commit_admission_defers_and_retries() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;

    // Sync a shared host first (no fence yet, so the commit flows).
    add_shared_host(&b, "admission-host");
    assert!(
        a.wait_for(
            || hosts_of(&a.store.document().expect("document"))
                .iter()
                .any(|host| host["id"] == "admission-host"),
            Duration::from_secs(10)
        )
        .await,
        "the shared host never reached alpha"
    );

    // Install an admission fence that fails while `blocked` is set.
    let blocked = Arc::new(AtomicBool::new(true));
    let blocked_flag = Arc::clone(&blocked);
    let admissions = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&admissions);
    a.sync.set_commit_admission(Some(Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        if blocked_flag.load(Ordering::SeqCst) {
            Err("admission unavailable".to_owned())
        } else {
            Ok(())
        }
    })));

    // B disables the shared host: A's projection would change, and the
    // admission fence must defer the commit instead of installing it.
    let mut settings = b
        .store
        .document()
        .expect("document")
        .get("settings")
        .cloned()
        .expect("settings");
    settings["hosts"]
        .as_array_mut()
        .expect("hosts")
        .iter_mut()
        .find(|host| host["id"] == "admission-host")
        .expect("the shared host")["enabled"] = json!(false);
    b.store.save_settings(&settings).expect("save settings");

    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_string(),
            Duration::from_secs(10)
        )
        .await,
        "the admission fence never deferred the commit"
    );
    assert!(
        admissions.load(Ordering::SeqCst) >= 1,
        "the admission fence never ran at the install point"
    );
    let host = hosts_of(&a.store.document().expect("document"))
        .into_iter()
        .find(|host| host["id"] == "admission-host")
        .expect("the shared host");
    assert_eq!(
        host["enabled"].as_bool(),
        Some(true),
        "the deferred projection installed its disable"
    );

    // Release the fence: the next reconcile installs the projection.
    blocked.store(false, Ordering::SeqCst);
    assert!(
        a.wait_for(
            || a.sync.status()["deferredApply"].is_null(),
            Duration::from_secs(10)
        )
        .await,
        "the deferral never cleared after release"
    );
    let host = hosts_of(&a.store.document().expect("document"))
        .into_iter()
        .find(|host| host["id"] == "admission-host")
        .expect("the shared host");
    assert_eq!(
        host["enabled"].as_bool(),
        Some(false),
        "the released projection never installed"
    );

    a.sync.close();
    b.sync.close();
}

/// Issue #105 review r2 (F5) regression: a peer revoked during the auth
/// window cannot re-establish. After the revoke, A refuses every reconnect B
/// attempts, so the revoked connection never comes back to send state.
#[tokio::test]
async fn a_revoked_peer_cannot_reconnect_after_auth() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;
    let b_id = b.id();
    let a_id = a.id();

    // Confirm the connection is live and state flows.
    add_shared_host(&b, "auth-host");
    assert!(
        a.wait_for(
            || hosts_of(&a.store.document().expect("document"))
                .iter()
                .any(|host| host["id"] == "auth-host"),
            Duration::from_secs(10)
        )
        .await,
        "the shared host never reached alpha"
    );

    // Revoke B on A: A's connection to B is cancelled and B leaves A's trust
    // store. B still trusts A, so B's reconciler keeps redialing.
    a.sync.revoke(&b_id).expect("revoke");
    assert!(
        a.sync.status()["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|peer| peer["id"] != b_id),
        "the revoked peer is still listed on alpha"
    );

    // Wait for B to observe the disconnect, then confirm it never reconnects:
    // every dial is refused because A no longer trusts B.
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id && peer["connected"] == false),
            Duration::from_secs(5)
        )
        .await,
        "beta never observed the disconnect"
    );
    assert!(
        !b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id && peer["connected"] == true),
            Duration::from_secs(4)
        )
        .await,
        "the revoked peer reconnected after auth"
    );

    a.sync.close();
    b.sync.close();
}

/// Issue #105 review r2 (F5) regression: a revoked connection cannot mutate
/// state. After the revoke, the peer's later edits never commit on the
/// revoking node — the connection is gone, and the trust rechecks at frame
/// commit refuse anything that slips through.
#[tokio::test]
async fn a_revoked_peer_cannot_mutate_state() {
    let a = Node::new();
    let b = Node::new();
    a.enable("alpha").await;
    b.enable("beta").await;
    pair(&a, &b).await;
    let b_id = b.id();
    let a_id = a.id();

    // B pushes a host; A applies it (the frame path is live).
    add_shared_host(&b, "frame-host-1");
    assert!(
        a.wait_for(
            || hosts_of(&a.store.document().expect("document"))
                .iter()
                .any(|host| host["id"] == "frame-host-1"),
            Duration::from_secs(10)
        )
        .await,
        "the first host never reached alpha"
    );

    // Revoke B on A and wait for B to observe the disconnect.
    a.sync.revoke(&b_id).expect("revoke");
    assert!(
        b.wait_for(
            || b.sync.status()["peers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|peer| peer["id"] == a_id && peer["connected"] == false),
            Duration::from_secs(5)
        )
        .await,
        "beta never observed the disconnect"
    );

    // B pushes another host after the revoke. Give B time to attempt
    // reconnects (all refused); its later edit must never commit on A.
    add_shared_host(&b, "frame-host-2");
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !hosts_of(&a.store.document().expect("document"))
            .iter()
            .any(|host| host["id"] == "frame-host-2"),
        "the revoked peer mutated alpha's state"
    );

    a.sync.close();
    b.sync.close();
}

/// Issue #105 review r2 (F5) regression: concurrent outbound pairings
/// recheck the fleet cap at insertion. The hub is pre-seeded with seven
/// paired peers, so only one of two pairings started at the same time may
/// insert — the other is refused at the trust insertion, not after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pairings_recheck_the_cap_at_insert() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut seeded = serde_json::Map::new();
    for index in 0..7 {
        seeded.insert(
            format!("{index:0>32}"),
            json!({
                "name": format!("seed-{index}"),
                "secret": format!("{:0>64}", index),
                "url": "",
            }),
        );
    }
    let saved = json!({
        "version": 1,
        "id": format!("{:0>32}", 999),
        "config": {
            "enabled": true,
            "bindAddress": "127.0.0.1",
            "port": 0,
            "deviceName": "hub",
        },
        "peers": seeded,
        "records": {},
        "clock": 0,
    });
    std::fs::write(
        dir.path().join("peer-sync.json"),
        serde_json::to_vec_pretty(&saved).expect("serialise saved state"),
    )
    .expect("write saved state");
    let store =
        Arc::new(WorkspaceStore::open(&dir.path().join("workspace.json")).expect("open store"));
    let hub = PeerSync::open(dir.path(), Arc::clone(&store)).expect("open hub");
    assert_eq!(
        hub.status()["peers"].as_array().map(Vec::len),
        Some(7),
        "the hub did not load its seeded trust store"
    );

    let p8 = Node::new();
    p8.enable("p8").await;
    let p9 = Node::new();
    p9.enable("p9").await;
    let pairing8 = p8.sync.pair().expect("pair 8");
    let url8 = pairing8["url"].as_str().expect("url 8").to_owned();
    let code8 = pairing8["code"].as_str().expect("code 8").to_owned();
    let pairing9 = p9.sync.pair().expect("pair 9");
    let url9 = pairing9["url"].as_str().expect("url 9").to_owned();
    let code9 = pairing9["code"].as_str().expect("code 9").to_owned();

    // Both pairings pass the pre-dial capacity check (7 < 8); only the
    // insertion-time recheck can stop the second one.
    let (first, second) = tokio::join!(hub.connect(&url8, &code8), hub.connect(&url9, &code9),);
    let admitted = [first, second]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(
        admitted, 1,
        "the fleet cap admitted more than one concurrent pairing"
    );
    assert_eq!(
        hub.status()["peers"].as_array().map(Vec::len),
        Some(8),
        "the hub did not end with exactly eight peers"
    );

    hub.close();
    p8.sync.close();
    p9.sync.close();
}
