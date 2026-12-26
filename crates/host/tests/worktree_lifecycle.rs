//! Disposable-repository checks for the host worktree lifecycle, mirroring
//! `tests/worktrees.py` and the lifecycle half of
//! `tests/worktree-boundaries.py`. The deployed suite mocks the agent
//! `create` step; the Rust port splits the launch out (prepare/confirm), so
//! "create failed" maps onto "prepare succeeded, confirm never ran".
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

use agentc2_core::worktree as wt;
use agentc2_host::worktree::Service;
use serde_json::{Value, json};

#[test]
fn v1_generic_retry_cannot_launch_a_rust_exercise_worktree() {
    let fixture = Fixture::new();
    let mut payload = fixture.payload(10001);
    let id = payload["operationId"].as_str().unwrap().to_owned();
    let base = git(&fixture.repo, &["rev-parse", "HEAD"]);
    payload["baseRef"] = json!(base);
    payload["rustExerciseId"] = json!("1".repeat(32));
    payload["expectedWorktreeRevision"] = json!("absent");
    fixture.service.prepare(&payload).unwrap();
    let path = fixture
        .root
        .path()
        .join("owned/records")
        .join(format!("{id}.json"));
    let ready: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["rustExerciseId"], payload["rustExerciseId"]);
    assert!(ready["sitrepSource"].is_null());
    let stripped = payload.as_object_mut().unwrap();
    stripped.remove("rustExerciseId");
    stripped.remove("expectedWorktreeRevision");
    assert!(
        fixture
            .service
            .prepare(&payload)
            .unwrap_err()
            .contains("Operation ID belongs")
    );
    if let Some(source) = std::env::var_os("AGENTC2_V1_WORKER_SOURCE") {
        for phase in ["ready", "provisioning"] {
            let mut snapshot = ready.clone();
            snapshot["state"] = json!(phase);
            let bytes = serde_json::to_vec(&snapshot).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let result = Command::new("python3").args(["-c", r#"
import json, pathlib, sys
source, root, payload_json = sys.argv[1:]
source = pathlib.Path(source)
# Evaluate the exact deployed helper modules (no entrypoint/SSH or real agent).
scope = {'__name__': 'fixture'}
for filename in ('worktrees.py', 'remote.py'):
    script = source / filename
    exec(compile(script.read_bytes(), str(script), 'exec'), scope)
scope['WORKTREE_ROOT'] = pathlib.Path(root)
def never_launch(*args, **kwargs):
    raise AssertionError('Shipped helper attempted to launch a contestant')
scope['create'] = never_launch
payload = json.loads(payload_json)
listed, = scope['worktree_list']()
# Use for retry reuses these fields from the row. Keep the exact original
# instructions/preset too so rejection cannot rely on changed dialog fields.
for key in ('operationId', 'repository', 'baseRef', 'slug', 'title', 'provider', 'transport'):
    payload[key] = listed[key]
assert listed['status']['owned'] and not listed['status']['active']
assert not listed.get('sitrepSource')
for override in ({}, {'recoverSitrep': True}, {'transport': 'chat'}, {'baseRef': ''}, {'expectedWorktreeRevision': 'absent'}):
    try:
        scope['worktree_launch']({**payload, **override})
    except ValueError as error:
        assert str(error) in ('Operation ID belongs to another or archived task', 'Worktree appeared after admission; inspect and review again'), error
    else:
        raise AssertionError('Shipped helper accepted a Rust contestant retry')
"#]).arg(&source).arg(fixture.root.path().join("owned")).arg(payload.to_string()).output().unwrap();
            assert!(
                result.status.success(),
                "{phase}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
}

struct TmuxGuard {
    name: String,
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["kill-session", "-t", &self.name])
            .status();
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git spawn");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_bytes(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git spawn");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// A disposable repository plus the owned-worktree root the service manages.
struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    service: Service,
    tmux: Vec<TmuxGuard>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = root.path().join("repository");
        std::fs::create_dir(&repo).expect("repository dir");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "AgentC2 fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(repo.join("README.md"), "fixture\n").expect("README");
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-qm", "Base"]);
        let service = Service::open(root.path().join("owned"));
        Self {
            root,
            repo,
            service,
            tmux: Vec::new(),
        }
    }

    fn payload(&self, number: u32) -> Value {
        json!({
            "operationId": format!("{number:032x}"),
            "repository": self.repo.to_string_lossy(),
            "baseRef": "HEAD",
            "slug": "task",
            "provider": "codex",
            "title": "task",
            "preset": null,
            "instructions": "",
        })
    }

    /// A real tmux session carrying the deployed identity options, so the
    /// service's reconciliation sees exactly what a launched agent shows.
    fn spawn_session(&mut self, name: &str, operation_id: &str, path: &str) {
        let exists = Command::new("tmux")
            .args(["has-session", "-t", &format!("={name}")])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        assert!(
            !exists,
            "test session name collides with a live session: {name}"
        );
        let status = Command::new("tmux")
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep",
                "300",
            ])
            .status()
            .expect("tmux spawn");
        assert!(status.success(), "tmux new-session failed");
        for (option, value) in [("@hq_worktree", operation_id), ("@hq_cwd", path)] {
            let status = Command::new("tmux")
                .args(["set-option", "-t", name, option, value])
                .status()
                .expect("tmux set-option");
            assert!(status.success());
        }
        self.tmux.push(TmuxGuard {
            name: name.to_owned(),
        });
    }

    /// A live session that carries no AgentC2 ownership options, the way an
    /// unrelated account's session or a CI fixture appears on the same server.
    fn spawn_unrelated_session(&mut self, name: &str) {
        let status = Command::new("tmux")
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep",
                "300",
            ])
            .status()
            .expect("tmux spawn");
        assert!(status.success(), "tmux new-session failed");
        self.tmux.push(TmuxGuard {
            name: name.to_owned(),
        });
    }

    fn record(&self, number: u32) -> Value {
        self.service
            .load_record(&format!("{number:032x}"))
            .expect("record load")
            .expect("record present")
    }
}

#[test]
fn ssh_launch_lease_serializes_provisioning_and_confirmation() {
    use agentc2_host::{
        history_lock::acquire_local,
        worktree_remote::{LAUNCH_MODE, MODE, protocol},
    };
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    let mut fixture = Fixture::new();
    let home = fixture.root.path().join("launch-host");
    std::fs::create_dir(&home).unwrap();
    let reader = |output: &mut BufReader<std::process::ChildStdout>| {
        let mut frame = String::new();
        output.read_line(&mut frame).unwrap();
        serde_json::from_str::<Value>(&frame).unwrap()
    };
    let mut lease = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
        .args([MODE, protocol(), LAUNCH_MODE])
        .env("HOME", &home)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = lease.stdin.take().unwrap();
    let mut output = BufReader::new(lease.stdout.take().unwrap());
    assert_eq!(reader(&mut output)["result"], "locked");
    assert!(
        acquire_local(&home).is_err(),
        "launch holds the deployed history lock"
    );
    let launch = fixture.payload(0x820);
    writeln!(input, "{}", json!({"action": "prepare", "payload": launch})).unwrap();
    let ready = reader(&mut output);
    assert_eq!(ready["result"]["launched"], false, "{ready}");
    let record = &ready["result"]["worktree"];
    let name = record["name"].as_str().unwrap();
    let operation_id = launch["operationId"].as_str().unwrap();
    let checkout = record["path"].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(Path::new(checkout).join("README.md")).unwrap(),
        "fixture\n"
    );
    fixture.spawn_session(name, operation_id, checkout);
    writeln!(
        input,
        "{}",
        json!({"action": "confirm", "payload": {"operationId": operation_id, "name": name}})
    )
    .unwrap();
    let confirmed = reader(&mut output);
    assert_eq!(confirmed["result"]["state"], "launched", "{confirmed}");
    drop(input);
    assert!(lease.wait().unwrap().success());
    assert!(acquire_local(&home).is_ok());
}

#[test]
fn ssh_helper_reviews_owned_files_and_fences_configured_filters() {
    use agentc2_host::worktree_remote::{MODE, protocol};
    use std::{io::Write, os::unix::fs::PermissionsExt, process::Stdio};

    let mut fixture = Fixture::new();
    let home = fixture.root.path().join("host-a");
    std::fs::create_dir(&home).unwrap();
    fixture.service = Service::open(home.join(".cache/agent-hq/worktrees"));
    let record = fixture.service.prepare(&fixture.payload(0x707)).unwrap()["worktree"].clone();
    let name = record["name"].as_str().unwrap();
    let operation_id = record["operationId"].as_str().unwrap();
    let checkout = record["path"].as_str().unwrap();
    fixture.spawn_session(name, operation_id, checkout);
    let payload = json!({"operationId": operation_id, "name": name});
    fixture.service.confirm(&payload).unwrap();
    let checkout = Path::new(checkout);
    std::fs::write(checkout.join("README.md"), "SSH review evidence\n").unwrap();
    let mut with_pr = fixture.service.load_record(operation_id).unwrap().unwrap();
    with_pr["pullRequest"] = json!({"repo": "", "number": 0});
    fixture.service.save_record(&with_pr).unwrap();
    let record_path = home
        .join(".cache/agent-hq/worktrees/records")
        .join(format!("{operation_id}.json"));
    let record_before_list = std::fs::read(&record_path).unwrap();
    let helper = |home: &Path, version: &str, action: &str, payload: &Value| -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentc2-host"))
            .args([MODE, version, action])
            .env("HOME", home)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let send = child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes());
        if version == protocol() {
            send.unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let listed = helper(&home, protocol(), "list", &Value::Null);
    assert_eq!(
        std::fs::read(&record_path).unwrap(),
        record_before_list,
        "SSH list must not refresh or save records"
    );
    let files = helper(&home, protocol(), "files", &payload);
    assert_eq!(files["result"][0]["path"], "README.md", "{files}");
    assert_eq!(listed["result"][0]["status"]["owned"], true, "{listed}");
    let mut changed = payload.clone();
    changed["fileId"] = files["result"][0]["id"].clone();
    let detail = helper(&home, protocol(), "detail", &changed);
    changed["revision"] = detail["result"]["revision"].clone();
    assert!(
        changed["revision"]
            .as_str()
            .is_some_and(|revision| !revision.is_empty()),
        "{detail}"
    );
    let inspected = helper(&home, protocol(), "inspect", &changed);
    assert_eq!(
        inspected["result"]["text"], "SSH review evidence\n",
        "{inspected}"
    );
    changed["revision"] = json!("stale");
    assert!(helper(&home, protocol(), "inspect", &changed)["error"].is_string());

    let sentinel = home.join("filter-executed");
    let filter = home.join("fixture-filter");
    std::fs::write(
        &filter,
        format!("#!/bin/sh\nprintf ran > {}\ncat\n", sentinel.display()),
    )
    .unwrap();
    std::fs::set_permissions(&filter, std::fs::Permissions::from_mode(0o700)).unwrap();
    git(
        &fixture.repo,
        &["config", "filter.fixture.clean", filter.to_str().unwrap()],
    );
    std::fs::write(
        checkout.join(".gitattributes"),
        "README.md filter=fixture\n",
    )
    .unwrap();
    assert!(fixture.service.files(&payload).is_ok());
    assert!(
        sentinel.is_file(),
        "the benign configured filter exercises ordinary Git"
    );
    std::fs::remove_file(&sentinel).unwrap();
    let blocked = helper(&home, protocol(), "files", &payload);
    assert!(blocked["error"].is_string(), "{blocked}");
    assert!(!sentinel.exists());
    assert!(
        helper(&home, "v0-unmatched", "list", &Value::Null)["error"]
            .as_str()
            .unwrap()
            .contains("unavailable")
    );
    for action in ["archive", "hunk"] {
        assert_eq!(
            helper(&home, protocol(), action, &payload)["error"],
            "SSH worktree review is read-only"
        );
    }
    assert_eq!(
        helper(&home, protocol(), "artifact", &payload)["error"],
        "Unsupported SSH worktree action"
    );
    assert!(!home.join(".agentc2-history.lock").exists());
    assert!(Path::new(record["path"].as_str().unwrap()).is_dir());
}

#[test]
#[ignore = "requires the isolated Linux SSH CI fixture and preinstalled matching helper"]
fn live_ssh_worktree_fixture() {
    use agentc2_host::chat_remote::cleanup_helper;
    use agentc2_host::worktree_remote::{Action, MODE, protocol, request};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted")
    );
    assert_eq!(std::env::var("AGENTC2_WORKTREE_SSH_CI").as_deref(), Ok("1"));
    const TARGET: &str = "agentc2-ci";
    const OPTS: &[&str] = &[
        "-T",
        "-a",
        "-x",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=10",
        "-p",
        "22",
    ];
    let known_hosts =
        PathBuf::from(std::env::var_os("RUNNER_TEMP").unwrap()).join("agentc2-ci-known-hosts");
    assert!(
        known_hosts.is_file(),
        "disposable known-hosts file is missing"
    );
    let config = Command::new("ssh")
        .args(OPTS)
        .args(["-G", "--", TARGET])
        .output()
        .unwrap();
    assert!(
        config.status.success(),
        "could not resolve the disposable SSH alias"
    );
    let config = String::from_utf8(config.stdout).unwrap();
    for (key, expected) in [
        ("hostname", "127.0.0.1"),
        ("user", "agentc2-qa"),
        ("port", "22"),
        ("hostkeyalias", TARGET),
        ("userknownhostsfile", known_hosts.to_str().unwrap()),
    ] {
        assert!(
            config
                .lines()
                .any(|line| line.split_once(' ') == Some((key, expected))),
            "disposable SSH alias did not match {key}"
        );
    }
    assert!(
        !config
            .lines()
            .any(|line| line.starts_with("proxycommand ") || line.starts_with("proxyjump ")),
        "disposable SSH fixture must not use a proxy"
    );
    for (action, error) in [
        ("archive", "SSH worktree review is read-only"),
        ("hunk", "SSH worktree review is read-only"),
    ] {
        let mut child = Command::new("ssh")
            .args(OPTS)
            .args(["--", TARGET, "agentc2-host", MODE, protocol(), action])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"null").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["protocol"], protocol());
        assert_eq!(reply["error"], error);
    }
    let listed = request(TARGET, 22, Action::List, &Value::Null).unwrap();
    assert!(listed.is_array(), "{listed}");
    assert!(
        request("", 0, Action::List, &Value::Null)
            .unwrap_err()
            .contains("Invalid SSH target")
    );

    // Keep the legacy session alive over this SSH connection. EOF triggers
    // fixture cleanup even if a later assertion unwinds.
    let mut child = Command::new("ssh")
        .args(OPTS)
        .args([
            "--",
            TARGET,
            "python3 -u -c 'import base64,sys;exec(base64.b64decode(sys.stdin.buffer.readline()))'",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let fixture = include_str!("../../../tests/fixtures/packaged-ssh-worktree.py");
    let source = format!(
        "import base64\nscope = {{'__name__': 'worktree_fixture'}}\nexec(base64.b64decode('{}'), scope)\nexec(base64.b64decode('{}'), scope)",
        STANDARD.encode(cleanup_helper()),
        STANDARD.encode(fixture),
    );
    writeln!(child.stdin.as_mut().unwrap(), "{}", STANDARD.encode(source)).unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let mut payload: Value = serde_json::from_str(&ready).expect("deployed fixture readiness");
    let list = request(TARGET, 22, Action::List, &Value::Null).unwrap();
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|row| row["operationId"] == payload["operationId"]
                && row["status"]["owned"] == true),
        "{list}"
    );
    let files = request(TARGET, 22, Action::Files, &payload).unwrap();
    assert_eq!(files[0]["path"], "fixture-review.txt", "{files}");
    payload["fileId"] = files[0]["id"].clone();
    let detail = request(TARGET, 22, Action::Detail, &payload).unwrap();
    payload["revision"] = detail["revision"].clone();
    let inspected = request(TARGET, 22, Action::Inspect, &payload).unwrap();
    let text = inspected["text"].as_str().unwrap();
    assert!(text.contains("ARTIFACT EVIDENCE ALPHA") && text.contains("DIFF EVIDENCE BRAVO"));

    let package =
        std::env::var_os("AGENTC2_WORKTREE_PREVIEW_DEB").expect("required preview package");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let smoke = Command::new("xvfb-run")
        .args([
            "-a",
            "-s",
            "-screen 0 1280x1200x24",
            "dbus-run-session",
            "--",
            "bash",
            "tests/rust-preview-smoke.sh",
        ])
        .arg(package)
        .current_dir(&root)
        .env("AGENTC2_PREVIEW_CHECK_SSH_WORKTREE", "1")
        .env("AGENTC2_PREVIEW_SSH_PORT", "22")
        .env(
            "AGENTC2_PREVIEW_EVIDENCE_DIR",
            root.join("test-results/rust-preview/worktree-ssh"),
        )
        .env_remove("AGENTC2_COMPANION_BUILD")
        .status()
        .unwrap();
    assert!(smoke.success(), "packaged SSH worktree review");
    drop(child.stdin.take());
    assert!(
        child.wait().unwrap().success(),
        "disposable SSH fixture cleanup"
    );
}

#[test]
fn prepare_creates_record_and_owned_worktree() {
    let fixture = Fixture::new();
    let result = fixture.service.prepare(&fixture.payload(1)).unwrap();
    assert_eq!(result["launched"], json!(false));
    let record = &result["worktree"];
    assert_eq!(record["state"], json!("ready"));
    let path = Path::new(record["path"].as_str().unwrap());
    assert!(path.is_dir());
    let token = wt::token(&format!("{:032x}", 1u32));
    assert_eq!(
        record["branch"],
        json!(format!("agentc2/task-{}", &token[..16]))
    );
    assert_eq!(record["name"], json!(format!("hq-{}", &token[..12])));
    // The record file exists on disk inside the 0700 records directory.
    let records = fixture.service.root().join("records");
    assert!(records.join(format!("{:032x}.json", 1u32)).exists());
    let listed = fixture.service.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["status"]["owned"], json!(true));
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
}

#[test]
fn parallel_isolation_and_idempotent_retry() {
    let fixture = Fixture::new();
    let first = fixture.service.prepare(&fixture.payload(1)).unwrap();
    // A worktree path is not the primary checkout: no nested launches.
    let mut secondary = fixture.payload(7);
    secondary["repository"] = json!(first["worktree"]["path"]);
    let error = fixture.service.prepare(&secondary).unwrap_err();
    assert!(error.contains("primary repository"), "{error}");
    let second = fixture.service.prepare(&fixture.payload(2)).unwrap();
    assert_ne!(first["worktree"]["path"], second["worktree"]["path"]);
    assert_ne!(first["worktree"]["branch"], second["worktree"]["branch"]);
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
    // A retry after a lost response reconciles without re-provisioning.
    let retry = fixture.service.prepare(&fixture.payload(1)).unwrap();
    assert_eq!(retry["launched"], json!(false));
    assert_eq!(retry["worktree"]["state"], json!("ready"));
    let listed = fixture.service.list().unwrap();
    assert!(
        listed
            .iter()
            .all(|item| item["status"]["owned"] == json!(true))
    );
}

#[test]
fn invalid_ref_fails_cleanly_and_launch_recovers() {
    let mut fixture = Fixture::new();
    let mut bad = fixture.payload(3);
    bad["baseRef"] = json!("missing-ref");
    assert!(fixture.service.prepare(&bad).is_err());
    assert!(fixture.service.list().unwrap().is_empty());
    // Provisioning survives a failed caller create step: the record stays
    // `ready` and a retry reconciles instead of replaying the mutation.
    let prepared = fixture.service.prepare(&fixture.payload(3)).unwrap();
    assert_eq!(prepared["worktree"]["state"], json!("ready"));
    // Confirm without the tmux identity refuses to mark launched.
    let confirm = json!({"operationId": format!("{:032x}", 3u32), "name": prepared["name"]});
    let error = fixture.service.confirm(&confirm).unwrap_err();
    assert!(error.contains("could not be confirmed"), "{error}");
    let name = prepared["name"].as_str().unwrap().to_owned();
    let path = prepared["worktree"]["path"].as_str().unwrap().to_owned();
    fixture.spawn_session(&format!("{name}-other"), &format!("{:032x}", 3u32), &path);
    assert!(
        fixture.service.confirm(&confirm).is_err(),
        "prefix match is not ownership"
    );
    // A real session carrying the exact identity lets confirm finish.
    fixture.spawn_session(&name, &format!("{:032x}", 3u32), &path);
    let record = fixture.service.confirm(&confirm).unwrap();
    assert_eq!(record["state"], json!("launched"));
    // The retry now reconciles as already launched: no second agent.
    let retry = fixture.service.prepare(&fixture.payload(3)).unwrap();
    assert_eq!(retry["launched"], json!(true));
    // A different slug under the same operation ID belongs to another task.
    let mut other = fixture.payload(3);
    other["slug"] = json!("other");
    let error = fixture.service.prepare(&other).unwrap_err();
    assert!(error.contains("belongs"), "{error}");
}

#[test]
fn recovery_revision_is_bound_to_the_reviewed_snapshot() {
    let mut fixture = Fixture::new();
    let payload = fixture.payload(15);
    fixture.service.prepare(&payload).unwrap();
    let revision = |fixture: &Fixture| {
        let listed = fixture.service.list().unwrap().remove(0);
        wt::revision_digest(&listed)
    };
    let reviewed_revision = revision(&fixture);
    let worktree = PathBuf::from(
        fixture
            .record(15)
            .get("path")
            .and_then(Value::as_str)
            .unwrap(),
    );
    // "absent" admission refuses an existing record.
    let mut absent = payload.clone();
    absent["expectedWorktreeRevision"] = json!("absent");
    let error = fixture.service.prepare(&absent).unwrap_err();
    assert!(error.contains("appeared after admission"), "{error}");
    // An unreviewed dirty file invalidates the recovery.
    std::fs::write(worktree.join("changed.txt"), "Unreviewed\n").unwrap();
    let mut reviewed = payload.clone();
    reviewed["expectedWorktreeRevision"] = json!(reviewed_revision);
    let error = fixture.service.prepare(&reviewed).unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    // Even a fresh digest of the dirty snapshot cannot authorize recovery.
    let dirty_revision = revision(&fixture);
    let mut reviewed_dirty = payload.clone();
    reviewed_dirty["expectedWorktreeRevision"] = json!(dirty_revision);
    let error = fixture.service.prepare(&reviewed_dirty).unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    std::fs::remove_file(worktree.join("changed.txt")).unwrap();
    // An active session invalidates the revision.
    let name = fixture.record(15)["name"].as_str().unwrap().to_owned();
    fixture.spawn_session(
        &name,
        &format!("{:032x}", 15u32),
        worktree.to_string_lossy().as_ref(),
    );
    let active_revision = revision(&fixture);
    let mut reviewed_active = payload.clone();
    reviewed_active["expectedWorktreeRevision"] = json!(active_revision);
    let error = fixture.service.prepare(&reviewed_active).unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    Command::new("tmux")
        .args(["kill-session", "-t", &name])
        .status()
        .unwrap();
    // A changed record invalidates the reviewed revision.
    let mut changed = fixture.record(15);
    changed["title"] = json!("Changed ownership record");
    fixture.service.save_record(&changed).unwrap();
    let error = fixture.service.prepare(&reviewed).unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    fixture.service.save_record(&fixture.record(15)).unwrap();
    // Restore the reviewed record and confirm the revision binds again.
    let mut restored = fixture.record(15);
    restored["title"] = json!("task");
    fixture.service.save_record(&restored).unwrap();
    let result = fixture.service.prepare(&reviewed).unwrap();
    assert_eq!(result["launched"], json!(false));
}

#[test]
fn concurrent_prepare_is_serialized_by_the_lock() {
    let fixture = Fixture::new();
    let service = &fixture.service;
    let payloads = [fixture.payload(21), fixture.payload(21)];
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = payloads
            .iter()
            .map(|payload| scope.spawn(move || service.prepare(payload)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("thread"))
            .collect::<Vec<_>>()
    });
    // The flock makes provisioning atomic: both racers reconcile the same
    // worktree instead of racing `git worktree add`.
    assert!(results[0].is_ok(), "{:?}", results[0].as_ref().err());
    assert!(results[1].is_ok(), "{:?}", results[1].as_ref().err());
    assert_eq!(
        results[0].as_ref().unwrap()["worktree"]["path"],
        results[1].as_ref().unwrap()["worktree"]["path"]
    );
    let listed = fixture.service.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(git(&fixture.repo, &["status", "--porcelain"]), "");
}

#[test]
fn sitrep_patch_applies_once_and_retained_recovery_fails_closed() {
    let fixture = Fixture::new();
    std::fs::write(fixture.repo.join("README.md"), "fixture\nhandoff\n").unwrap();
    let patch = git_bytes(
        &fixture.repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--binary",
            "--full-index",
            "HEAD",
        ],
    );
    use base64::Engine;
    let payload_with_sitrep = |number: u32| {
        let mut payload = fixture.payload(number);
        payload["sitrep"] = json!({
            "patchBase64": base64::engine::general_purpose::STANDARD.encode(&patch),
            "digest": wt::sha256_hex(&patch),
            "source": {"hostId": "qa", "operationId": "source"},
        });
        payload
    };
    // An invalid digest never creates a task.
    let mut invalid = payload_with_sitrep(31);
    invalid["sitrep"]["digest"] = json!("not-a-digest");
    assert!(fixture.service.prepare(&invalid).is_err());
    assert!(fixture.service.list().unwrap().is_empty());
    // The patch applies exactly once; a retry sees the recorded digest.
    let prepared = fixture.service.prepare(&payload_with_sitrep(11)).unwrap();
    let record = &prepared["worktree"];
    assert_eq!(record["state"], json!("ready"));
    assert_eq!(record["sitrepApplied"], json!(wt::sha256_hex(&patch)));
    let worktree = Path::new(record["path"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(worktree.join("README.md")).unwrap(),
        "fixture\nhandoff\n"
    );
    let retry = fixture.service.prepare(&payload_with_sitrep(11)).unwrap();
    assert_eq!(retry["launched"], json!(false));
    assert_eq!(
        std::fs::read_to_string(worktree.join("README.md")).unwrap(),
        "fixture\nhandoff\n"
    );
    // Re-entered instructions cannot rewrite a retained transfer. Exact
    // original retries remain idempotent and never reapply the patch.
    let prepared_12 = fixture.service.prepare(&payload_with_sitrep(12)).unwrap();
    let worktree_12 = Path::new(prepared_12["worktree"]["path"].as_str().unwrap());
    let operation_12 = prepared_12["worktree"]["operationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let before_recovery = fixture.service.load_record(&operation_12).unwrap().unwrap();
    let mut recovery = fixture.payload(12);
    recovery["instructions"] = json!("Re-entered objective");
    recovery["recoverSitrep"] = json!(true);
    let error = fixture.service.prepare(&recovery).unwrap_err();
    assert!(
        error.contains("Retained SitRep recovery is unavailable"),
        "{error}"
    );
    assert_eq!(
        fixture.service.load_record(&operation_12).unwrap(),
        Some(before_recovery.clone())
    );
    assert_eq!(
        std::fs::read_to_string(worktree_12.join("README.md")).unwrap(),
        "fixture\nhandoff\n"
    );
    let unpatched = fixture.payload(12);
    assert!(
        fixture
            .service
            .prepare(&unpatched)
            .unwrap_err()
            .contains("Retained SitRep recovery is unavailable")
    );
    assert_eq!(
        fixture.service.load_record(&operation_12).unwrap(),
        Some(before_recovery)
    );
    let exact_retry = fixture.service.prepare(&payload_with_sitrep(12)).unwrap();
    assert_eq!(exact_retry["launched"], json!(false));
    assert_eq!(
        std::fs::read_to_string(worktree_12.join("README.md")).unwrap(),
        "fixture\nhandoff\n"
    );
}

#[test]
fn branch_collision_is_left_untouched() {
    let fixture = Fixture::new();
    let token = wt::token(&format!("{:032x}", 8u32));
    let branch = format!("agentc2/task-{}", &token[..16]);
    git(&fixture.repo, &["branch", &branch]);
    let before = git(&fixture.repo, &["rev-parse", &branch]);
    let error = fixture.service.prepare(&fixture.payload(8)).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(git(&fixture.repo, &["rev-parse", &branch]), before);
    assert!(fixture.service.list().unwrap().is_empty());
}

#[test]
fn recorded_provisioning_reuses_the_exact_commit() {
    let fixture = Fixture::new();
    let operation_id = format!("{:032x}", 5u32);
    let token = wt::token(&operation_id);
    let branch = format!("agentc2/task-{}", &token[..16]);
    // The service canonicalizes the repository the same way the deployed
    // helper does; the hand-built record must agree.
    let repo_text = fixture.repo.canonicalize().unwrap();
    let repo_text = repo_text.to_string_lossy().into_owned();
    let path = fixture
        .service
        .root()
        .join("paths")
        .join(&wt::sha256_hex(repo_text.as_bytes())[..16])
        .join(&operation_id);
    let commit = git(&fixture.repo, &["rev-parse", "HEAD"]);
    // The deployed record a lost SSH response leaves behind: provisioned,
    // branch created, response never confirmed.
    let mut request =
        json!({"provider": "codex", "title": "task", "preset": null, "instructions": ""});
    request["repository"] = json!(&repo_text);
    request["baseRef"] = json!("HEAD");
    request["branch"] = json!(&branch);
    request["path"] = json!(path.to_string_lossy());
    request["name"] = json!(format!("hq-{}", &token[..12]));
    let record = json!({
        "operationId": operation_id,
        "requestDigest": wt::request_digest(&request),
        "repository": repo_text,
        "baseRef": "HEAD",
        "baseCommit": commit,
        "branch": branch,
        "path": path.to_string_lossy(),
        "name": format!("hq-{}", &token[..12]),
        "provider": "codex",
        "transport": "terminal",
        "slug": "task",
        "title": "task",
        "presetName": "",
        "hasInstructions": false,
        "state": "provisioning",
        "sitrepSource": null,
    });
    fixture.service.save_record(&record).unwrap();
    git(&fixture.repo, &["branch", &branch, &commit]);
    let result = fixture.service.prepare(&fixture.payload(5)).unwrap();
    assert_eq!(result["launched"], json!(false));
    assert_eq!(result["worktree"]["state"], json!("ready"));
    assert!(path.is_dir());
}

#[test]
fn registered_path_with_an_independent_checkout_is_not_owned() {
    let fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(0x708)).unwrap()["worktree"].clone();
    let path = Path::new(record["path"].as_str().unwrap());
    // Model a stale Git registration with only disposable repositories.
    std::fs::rename(path, fixture.root.path().join("original-checkout")).unwrap();
    std::fs::create_dir(path).unwrap();
    git(path, &["init", "-q"]);
    assert_eq!(
        fixture.service.state(&record, false).unwrap()["owned"],
        false
    );
    assert!(
        fixture
            .service
            .archive(&json!({"operationId":record["operationId"]}))
            .is_err()
    );
    assert!(path.join(".git").is_dir());
}

#[test]
fn archive_refuses_a_renamed_carrier_session() {
    let mut fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(0x709)).unwrap()["worktree"].clone();
    let name = record["name"].as_str().unwrap();
    let renamed = format!("{name}-renamed-fixture");
    let path = record["path"].as_str().unwrap();
    fixture.spawn_session(name, record["operationId"].as_str().unwrap(), path);
    assert!(
        Command::new("tmux")
            .args(["rename-session", "-t", name, &renamed])
            .status()
            .unwrap()
            .success()
    );
    fixture.tmux.last_mut().unwrap().name = renamed;
    assert!(
        fixture
            .service
            .archive(&json!({"operationId":record["operationId"]}))
            .unwrap_err()
            .contains("inactive")
    );
    assert!(Path::new(path).is_dir());
}

#[test]
fn archive_preserves_dirty_unmerged_and_unowned_files() {
    let fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(4)).unwrap()["worktree"].clone();
    let path = PathBuf::from(record["path"].as_str().unwrap());
    let unrelated = fixture.root.path().join("unrelated.txt");
    std::fs::write(&unrelated, "safe").unwrap();
    std::fs::write(path.join("dirty.txt"), "work").unwrap();
    let archive = json!({"operationId": record["operationId"]});
    let error = fixture.service.archive(&archive).unwrap_err();
    assert!(error.contains("clean"), "{error}");
    std::fs::remove_file(path.join("dirty.txt")).unwrap();
    git(&path, &["commit", "--allow-empty", "-qm", "Unmerged"]);
    let error = fixture.service.archive(&archive).unwrap_err();
    assert!(error.contains("merged"), "{error}");
    assert!(path.exists() && unrelated.exists());
    git(
        &fixture.repo,
        &["merge", "--ff-only", record["branch"].as_str().unwrap()],
    );
    let listed = fixture.service.list().unwrap();
    let current = listed[0]["status"]["headCommit"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut stale = archive.clone();
    stale["expectedHeadCommit"] = json!("a".repeat(40));
    let error = fixture.service.archive(&stale).unwrap_err();
    assert!(error.contains("HEAD changed"), "{error}");
    assert!(path.exists());
    let mut fresh = archive;
    fresh["expectedHeadCommit"] = json!(current);
    let archived = fixture.service.archive(&fresh).unwrap();
    assert_eq!(archived["state"], json!("archived"));
    assert!(!path.exists());
    assert!(unrelated.exists());
}

#[test]
fn archive_refuses_when_ownership_cannot_be_read() {
    let fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(8)).unwrap()["worktree"].clone();
    let path = PathBuf::from(record["path"].as_str().unwrap());
    let archive = json!({"operationId": record["operationId"]});
    std::fs::write(path.join("dirty.txt"), "work").unwrap();
    // A session whose name matches but which has no AgentC2 options is still
    // ownership evidence by name, so the refusal must mention the archive
    // preconditions rather than silently archiving.
    let name = record["name"].as_str().unwrap().to_owned();
    let status = Command::new("tmux")
        .args([
            "new-session",
            "-d",
            "-s",
            &name,
            "-x",
            "80",
            "-y",
            "24",
            "sleep",
            "300",
        ])
        .status()
        .expect("tmux spawn");
    assert!(status.success());
    let _guard = TmuxGuard { name: name.clone() };
    let error = fixture.service.archive(&archive).unwrap_err();
    assert!(!error.is_empty(), "archive must refuse");
    assert!(path.exists(), "a refused archive must keep the worktree");
}

#[test]
fn archive_is_not_aborted_by_an_unrelated_session() {
    let mut fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(7)).unwrap()["worktree"].clone();
    let path = PathBuf::from(record["path"].as_str().unwrap());
    let operation = record["operationId"].as_str().unwrap().to_owned();
    let archive = json!({"operationId": record["operationId"]});
    std::fs::write(path.join("dirty.txt"), "work").unwrap();

    // An unrelated session (no AgentC2 options) must not abort the archive: the
    // dirty-file refusal is what the operator needs to see.
    fixture.spawn_unrelated_session("unrelated-account-session");
    let error = fixture.service.archive(&archive).unwrap_err();
    assert!(error.contains("clean"), "{error}");

    // A session claiming this worktree must still count as active ownership,
    // even under a name the record does not use. The "unreadable option"
    // branch is not covered here: it cannot be produced deterministically
    // without forging a failing tmux, and the helper that decides it is
    // `archive_session_option_state`.
    fixture.spawn_session("renamed-owner", &operation, path.to_string_lossy().as_ref());
    std::fs::remove_file(path.join("dirty.txt")).unwrap();
    let error = fixture.service.archive(&archive).unwrap_err();
    assert!(
        error.contains("inactive") && error.contains("clean") && error.contains("merged"),
        "a session claiming this worktree must keep it active: {error}"
    );
    assert!(path.exists(), "a refused archive must keep the worktree");
}

#[test]
fn archive_rejects_record_redirected_to_unowned_worktree() {
    let fixture = Fixture::new();
    let record = fixture.service.prepare(&fixture.payload(6)).unwrap()["worktree"].clone();
    let outside = fixture.root.path().join("outside-managed-root");
    git(
        &fixture.repo,
        &[
            "worktree",
            "move",
            record["path"].as_str().unwrap(),
            outside.to_string_lossy().as_ref(),
        ],
    );
    let mut redirected = record.clone();
    redirected["path"] = json!(outside.to_string_lossy());
    fixture.service.save_record(&redirected).unwrap();
    let error = fixture
        .service
        .archive(&json!({"operationId": record["operationId"]}))
        .unwrap_err();
    assert!(error.contains("ownership"), "{error}");
    assert!(outside.exists());
}

#[test]
fn unsafe_records_and_locks_are_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    // A symlinked record is unsafe.
    let records = fixture.service.root().join("records");
    std::fs::create_dir_all(&records).unwrap();
    let target = fixture.root.path().join("elsewhere.json");
    std::fs::write(&target, "{}").unwrap();
    let link = records.join(format!("{:032x}.json", 41u32));
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = fixture
        .service
        .load_record(&format!("{:032x}", 41u32))
        .unwrap_err();
    assert!(error.contains("unsafe"), "{error}");
    // A record whose operation ID disagrees has changed.
    std::fs::remove_file(&link).unwrap();
    let mismatched = records.join(format!("{:032x}.json", 42u32));
    std::fs::write(
        &mismatched,
        serde_json::to_string(&json!({"operationId": format!("{:032x}", 43u32)})).unwrap(),
    )
    .unwrap();
    let error = fixture
        .service
        .load_record(&format!("{:032x}", 42u32))
        .unwrap_err();
    assert!(error.contains("changed"), "{error}");
    // A symlinked locks directory is unsafe.
    let locks_target = fixture.root.path().join("locks-elsewhere");
    std::fs::create_dir(&locks_target).unwrap();
    std::fs::set_permissions(&locks_target, std::fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::symlink(&locks_target, fixture.service.root().join("locks")).unwrap();
    let error = fixture.service.prepare(&fixture.payload(44)).unwrap_err();
    assert!(error.contains("lock directory is unsafe"), "{error}");
    assert_eq!(
        std::fs::metadata(&locks_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(std::fs::read_dir(locks_target).unwrap().count(), 0);
}

#[test]
fn record_storage_requires_a_real_records_directory() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let records = fixture.service.root().join("records");
    let target = fixture.root.path().join("other-directory");
    std::fs::create_dir_all(fixture.service.root()).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::symlink(&target, &records).unwrap();
    let record = json!({"operationId": format!("{:032x}", 45u32)});
    assert!(fixture.service.save_record(&record).is_err());
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o750
    );
    assert_eq!(std::fs::read_dir(target).unwrap().count(), 0);
}

#[test]
fn list_marks_unreadable_records() {
    let fixture = Fixture::new();
    let records = fixture.service.root().join("records");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(format!("{:032x}.json", 51u32)), "not json").unwrap();
    let listed = fixture.service.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["state"], json!("unreadable"));
    assert_eq!(listed[0]["status"]["owned"], json!(false));
}
