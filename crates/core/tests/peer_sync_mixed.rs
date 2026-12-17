//! Mixed-fleet acceptance evidence for sub-issue #105: the deployed Electron
//! peer sync (`electron/peer-sync.cjs`, unmodified, driven by
//! `tests/peer-sync-mixed-driver.cjs`) pairs against the Rust service over the
//! real wire protocol, exchanges shared configuration in both directions, has
//! its Rust peer revoked, and an Electron install rolls back onto the state
//! the Rust service wrote.
//!
//! This is the cross-implementation proof: the Electron side is the deployed
//! JavaScript, so a wire-format, transcript, or credential divergence fails
//! here rather than in the field.

use std::{process::Stdio, sync::Arc, time::Duration};

use agentc2_core::{peer_sync::PeerSync, workspace_store::WorkspaceStore};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

const DRIVER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/helpers/peer-sync-mixed-driver.cjs"
);

/// The Node process running the deployed Electron peer sync.
struct Driver {
    child: tokio::process::Child,
    lines: BufReader<tokio::process::ChildStdout>,
    stderr: BufReader<tokio::process::ChildStderr>,
    #[allow(dead_code)]
    electron_dir: tempfile::TempDir,
}

impl Driver {
    /// Spawn the driver and consume its startup pairing event.
    async fn start() -> (Self, Value) {
        let electron_dir = tempfile::tempdir().expect("electron temp dir");
        let mut child = Command::new("node")
            .arg(DRIVER)
            .arg(electron_dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the mixed-fleet node driver");
        let stdout = child.stdout.take().expect("driver stdout");
        let stderr = child.stderr.take().expect("driver stderr");
        let mut driver = Self {
            child,
            lines: BufReader::new(stdout),
            stderr: BufReader::new(stderr),
            electron_dir,
        };
        let paired = driver.expect_event("paired").await;
        (driver, paired)
    }

    /// Drain what the driver wrote to stderr so a failure carries a diagnosis
    /// (a missing dependency or a platform error shows up here, not as a bare
    /// "exited before answering").
    async fn stderr_tail(&mut self) -> String {
        let mut text = String::new();
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            self.stderr.read_to_string(&mut text),
        )
        .await;
        if drained.is_err() || text.trim().is_empty() {
            return String::new();
        }
        format!("; driver stderr: {}", text.trim())
    }

    async fn next_line(&mut self) -> Value {
        let mut line = String::new();
        let read = self
            .lines
            .read_line(&mut line)
            .await
            .expect("read driver output");
        assert!(
            read > 0,
            "the node driver exited before answering{}",
            self.stderr_tail().await
        );
        serde_json::from_str(line.trim()).expect("driver output is JSON")
    }

    /// Send one command and wait for its answer, failing on driver errors.
    async fn command(&mut self, value: Value) -> Value {
        let stdin = self.child.stdin.as_mut().expect("driver stdin");
        stdin
            .write_all(format!("{value}\n").as_bytes())
            .await
            .expect("write driver command");
        let event = match value.get("cmd").and_then(Value::as_str) {
            Some("add_host") => "added",
            Some("records") => "records",
            Some("status") => "status",
            Some("connect") => "connected",
            Some("revoke") => "revoked",
            Some("second") => "second_paired",
            Some("second_status") => "second_status",
            Some("rollback") => "rollback",
            other => panic!("unhandled driver command {other:?}"),
        };
        self.expect_event(event).await
    }

    async fn expect_event(&mut self, event: &str) -> Value {
        loop {
            let value = self.next_line().await;
            match value.get("event").and_then(Value::as_str) {
                Some(name) if name == event => return value,
                Some("error") => {
                    panic!(
                        "the node driver failed: {value}{}",
                        self.stderr_tail().await
                    )
                }
                _ => continue,
            }
        }
    }

    async fn exit(&mut self) {
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = stdin.write_all(b"{\"cmd\":\"exit\"}\n").await;
        }
        let _ = self.child.wait().await;
    }
}

/// One isolated desktop installation: its own workspace store and peer-sync
/// state directory, exactly as a real install has its own user-data folder.
struct Node {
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

    async fn enable(&self, name: &str) {
        self.sync
            .configure(&json!({
                "enabled": true,
                "bindAddress": "127.0.0.1",
                "port": 0,
                "deviceName": name,
            }))
            .await
            .expect("configure peer sync");
    }

    fn id(&self) -> String {
        self.sync.status()["id"]
            .as_str()
            .expect("peer id")
            .to_owned()
    }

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

    /// Whether this install reports `id` as a connected peer.
    fn peer_connected(&self, id: &str) -> bool {
        self.sync.status()["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|peer| peer["id"] == id && peer["connected"] == true)
    }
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

fn has_host(node: &Node, id: &str) -> bool {
    node.store.document().ok().is_some_and(|document| {
        document
            .get("settings")
            .and_then(|settings| settings.get("hosts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|host| host.get("id").and_then(Value::as_str) == Some(id))
    })
}

#[tokio::test]
async fn electron_and_rust_installs_pair_sync_revoke_and_roll_back() {
    let (mut driver, paired) = Driver::start().await;
    let _electron_url = paired["url"].as_str().expect("electron url").to_owned();
    let _electron_code = paired["code"].as_str().expect("electron code").to_owned();
    let electron_id = paired["id"].as_str().expect("electron id").to_owned();

    // The Rust install listens; the deployed Electron install dials it with a
    // pairing code. This exercises Electron's dial client against the Rust
    // accept server.
    let rust = Node::new();
    rust.enable("Rust-mixed").await;
    let rust_pairing = rust.sync.pair().expect("rust pairing");
    let rust_url = rust_pairing["url"].as_str().expect("rust url").to_owned();
    let rust_code = rust_pairing["code"].as_str().expect("rust code").to_owned();
    let rust_id = rust.id();

    let connected = driver
        .command(json!({
            "cmd": "connect", "url": rust_url, "code": rust_code,
        }))
        .await;
    assert!(
        connected["status"]["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|peer| peer["id"] == rust_id && peer["connected"] == true),
        "the Electron install never connected to the Rust listener: {connected}",
    );
    assert!(
        rust.wait_for(|| rust.peer_connected(&electron_id), Duration::from_secs(5))
            .await,
        "the Rust install never saw the Electron peer connected",
    );

    // Electron -> Rust: a host the Electron install adds must reach the Rust
    // store over the wire.
    driver
        .command(json!({ "cmd": "add_host", "id": "mixed-host" }))
        .await;
    assert!(
        rust.wait_for(|| has_host(&rust, "mixed-host"), Duration::from_secs(8))
            .await,
        "the Electron host never reached the Rust store",
    );

    // Rust -> Electron: a host the Rust store adds must appear in the Electron
    // install's synced records.
    add_shared_host(&rust, "rust-host");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let answer = driver.command(json!({ "cmd": "records" })).await;
        if answer["records"].get("[\"host\",\"rust-host\"]").is_some() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let status = driver.command(json!({ "cmd": "status" })).await;
            panic!(
                "the Rust host never reached the Electron records. \
                 Electron status: {status}. Rust status: {}",
                rust.sync.status(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The other direction of the handshake: Rust's dial client against the
    // Electron accept server, through a second Electron install, because a
    // peer already paired cannot re-pair.
    let second_dir = tempfile::tempdir().expect("second electron temp dir");
    let second = driver
        .command(json!({ "cmd": "second", "directory": second_dir.path() }))
        .await;
    let second_url = second["url"].as_str().expect("second url").to_owned();
    let second_code = second["code"].as_str().expect("second code").to_owned();
    let second_id = second["id"].as_str().expect("second id").to_owned();
    rust.sync
        .connect(&second_url, &second_code)
        .await
        .expect("rust dials the second Electron install");
    assert!(
        rust.wait_for(|| rust.peer_connected(&second_id), Duration::from_secs(5))
            .await,
        "the Rust install never connected to the second Electron install",
    );
    let second_status = driver.command(json!({ "cmd": "second_status" })).await;
    assert!(
        second_status["status"]["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|peer| peer["id"] == rust_id && peer["connected"] == true),
        "the second Electron install never saw the Rust peer connected: {second_status}",
    );

    // Revocation: the first Electron install revokes the Rust peer; it drops
    // the peer and the Rust side sees the connection go down.
    driver
        .command(json!({ "cmd": "revoke", "id": rust_id }))
        .await;
    let revoked = driver.command(json!({ "cmd": "status" })).await;
    assert!(
        revoked["status"]["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|peer| peer["id"] != rust_id),
        "the revoked Rust peer is still listed: {revoked}",
    );
    assert!(
        rust.wait_for(
            || !rust.peer_connected(&electron_id),
            Duration::from_secs(5),
        )
        .await,
        "the Rust install never saw the revocation disconnect",
    );

    // Rollback: a fresh Electron install loads the directory the Rust service
    // wrote — identity, trust store, and synced records all survive.
    let rollback = driver
        .command(json!({ "cmd": "rollback", "directory": rust.dir.path() }))
        .await;
    assert_eq!(
        rollback["id"],
        json!(rust_id),
        "rollback lost the Rust identity"
    );
    assert_eq!(
        rollback["error"],
        json!(""),
        "the rolled-back install reports an error: {rollback}",
    );
    assert!(
        rollback["peers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|peer| peer["id"] == electron_id),
        "rollback lost the paired Electron peer: {rollback}",
    );
    let record_keys: Vec<String> = rollback["recordKeys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    assert!(
        record_keys
            .iter()
            .any(|key| key == "[\"host\",\"mixed-host\"]"),
        "rollback lost the Electron host record: {rollback}",
    );
    assert!(
        record_keys
            .iter()
            .any(|key| key == "[\"host\",\"rust-host\"]"),
        "rollback lost the Rust host record: {rollback}",
    );

    driver.exit().await;
    rust.sync.close();
}
