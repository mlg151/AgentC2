//! Revision-checked diff review on a disposable repository, mirroring
//! `tests/worktree-diff.py` and `tests/worktree-diff-boundaries.py`, plus
//! the acceptance check that a worktree provisioned by the deployed
//! v0.4.x helper opens cleanly in the Rust service.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use agentc2_core::worktree as wt;
use agentc2_host::worktree::Service;
use serde_json::{Value, json};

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

/// A launched, owned worktree ready for diff review.
struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    service: Service,
    worktree: PathBuf,
    name: String,
    operation_id: String,
    tmux: Vec<TmuxGuard>,
}

impl Fixture {
    fn new(seed: u32) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let repo = root.path().join("base");
        std::fs::create_dir(&repo).expect("repository dir");
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.name", "Fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(
            repo.join("changes.txt"),
            (1..=30)
                .map(|number| format!("line {number}\n"))
                .collect::<String>(),
        )
        .unwrap();
        std::fs::write(repo.join("space ü\nname.txt"), "original\n").unwrap();
        std::fs::write(repo.join("binary.bin"), [0u8, 1, 2]).unwrap();
        std::fs::write(repo.join("large.txt"), "small\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "Base"]);
        let service = Service::open(root.path().join("owned"));
        let operation_id = format!("{:032x}", seed);
        let mut fixture = Self {
            root,
            repo: repo.clone(),
            service,
            worktree: PathBuf::new(),
            name: String::new(),
            operation_id: operation_id.clone(),
            tmux: Vec::new(),
        };
        let payload = json!({
            "operationId": operation_id,
            "repository": repo.to_string_lossy(),
            "baseRef": "HEAD",
            "slug": "diff-qa",
            "provider": "codex",
            "title": "Fixture",
            "preset": null,
            "instructions": "",
        });
        let prepared = fixture.service.prepare(&payload).unwrap();
        fixture.name = prepared["name"].as_str().unwrap().to_owned();
        fixture.worktree = PathBuf::from(prepared["worktree"]["path"].as_str().unwrap());
        // The deployed suite mocks tmux; a real disposable session carrying
        // the identity options exercises the same reconciliation.
        fixture.spawn_session();
        fixture
            .service
            .confirm(&json!({"operationId": operation_id, "name": fixture.name}))
            .unwrap();
        fixture
    }

    fn spawn_session(&mut self) {
        let exists = Command::new("tmux")
            .args(["has-session", "-t", &self.name])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        assert!(!exists, "test session name collides: {}", self.name);
        let status = Command::new("tmux")
            .args([
                "new-session",
                "-d",
                "-s",
                &self.name,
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
        for (option, value) in [
            ("@hq_worktree", self.operation_id.as_str()),
            ("@hq_cwd", self.worktree.to_string_lossy().as_ref()),
        ] {
            let status = Command::new("tmux")
                .args(["set-option", "-t", &self.name, option, value])
                .status()
                .expect("tmux set-option");
            assert!(status.success());
        }
        self.tmux.push(TmuxGuard {
            name: self.name.clone(),
        });
    }
}

impl Fixture {
    fn request(&self) -> Value {
        json!({"operationId": self.operation_id, "name": self.name})
    }

    fn files(&self) -> Vec<Value> {
        self.service
            .files(&self.request())
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    fn file(&self, name: &str) -> Value {
        self.files()
            .into_iter()
            .find(|item| item["path"] == json!(name))
            .unwrap_or_else(|| panic!("no changed file {name:?}"))
    }

    fn detail(&self, file: &Value) -> Value {
        self.service
            .detail(
                &json!({"operationId": self.operation_id, "name": self.name, "fileId": file["id"]}),
            )
            .unwrap()
    }

    fn act(&self, file: &Value, detail: &Value, hunk: &Value, operation: &str) -> Value {
        self.service
            .hunk_action(&json!({
                "operationId": self.operation_id,
                "name": self.name,
                "fileId": file["id"],
                "revision": detail["revision"],
                "hunkId": hunk["id"],
                "operation": operation,
            }))
            .unwrap_or_else(|error| panic!("hunk action {operation} failed: {error}"))
    }
}

#[test]
fn artifact_read_is_readonly_revision_bound_and_path_isolated() {
    let fixture = Fixture::new(0x101);
    let target = fixture.worktree.join("verification.txt");
    std::fs::write(&target, "PASS fixture checks\n").unwrap();
    let status = git(&fixture.worktree, &["status", "--porcelain"]);
    let request = json!({"operationId": fixture.operation_id, "path": "verification.txt"});
    let artifact = fixture.service.artifact_read(&request).unwrap();
    assert_eq!(artifact["text"], json!("PASS fixture checks\n"));
    assert_eq!(
        artifact["revision"],
        json!(wt::sha256_hex(b"PASS fixture checks\n"))
    );
    assert_eq!(
        git(&fixture.worktree, &["status", "--porcelain"]),
        status,
        "artifact inspection must not touch the worktree"
    );
    std::fs::write(&target, "Changed result\n").unwrap();
    let error = fixture
        .service
        .artifact_read(&json!({"operationId": fixture.operation_id, "path": "verification.txt", "revision": artifact["revision"]}))
        .unwrap_err();
    assert!(error.contains("revision changed"), "{error}");
    std::os::unix::fs::symlink(
        fixture.repo.join("changes.txt"),
        fixture.worktree.join("outside-link"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&fixture.repo, fixture.worktree.join("directory-link")).unwrap();
    for name in [
        "../changes.txt",
        "/etc/passwd",
        ".env",
        ".git/config",
        "outside-link",
        "directory-link/changes.txt",
        "binary.bin",
    ] {
        let error = fixture
            .service
            .artifact_read(&json!({"operationId": fixture.operation_id, "path": name}))
            .unwrap_err();
        assert!(!error.is_empty(), "artifact path {name:?} must be rejected");
    }
    std::fs::write(fixture.worktree.join("large.txt"), "x".repeat(256_001)).unwrap();
    let error = fixture
        .service
        .artifact_read(&json!({"operationId": fixture.operation_id, "path": "large.txt"}))
        .unwrap_err();
    assert!(error.contains("256000"), "{error}");
    let error = fixture
        .service
        .artifact_read(&json!({"operationId": "b".repeat(32), "path": "verification.txt"}))
        .unwrap_err();
    assert!(error.contains("owned"), "{error}");
}

#[test]
fn stage_one_hunk_revert_another_and_reject_stale() {
    let fixture = Fixture::new(0x102);
    let path = fixture.worktree.join("changes.txt");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("line 2\n", "line TWO\n")
            .replace("line 25\n", "line TWENTYFIVE\n"),
    )
    .unwrap();
    let file = fixture.file("changes.txt");
    let detail = fixture.detail(&file);
    assert_eq!(detail["unstaged"].as_array().unwrap().len(), 2);
    let first = detail["unstaged"][0].clone();
    let second = detail["unstaged"][1].clone();
    fixture.act(&file, &detail, &first, "stage");
    let staged = git(
        &fixture.worktree,
        &["diff", "--cached", "--", "changes.txt"],
    );
    assert!(staged.contains("line TWO"));
    assert!(!staged.contains("line TWENTYFIVE"));
    // The stale detail no longer describes the worktree.
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": file["id"],
            "revision": detail["revision"],
            "hunkId": second["id"],
            "operation": "revert",
        }))
        .unwrap_err();
    assert!(error.contains("changed"), "{error}");
    let current = fixture.detail(&file);
    assert_eq!(current["unstaged"].as_array().unwrap().len(), 1);
    fixture.act(&file, &current, &current["unstaged"][0], "revert");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("line 25\n"));
    assert!(text.contains("line TWO\n"));
    assert!(fixture.file("changes.txt")["staged"] == json!(true));
}

#[test]
fn unstage_one_hunk_preserves_the_worktree() {
    let fixture = Fixture::new(0x111);
    let path = fixture.worktree.join("changes.txt");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("line 2\n", "line TWO\n"),
    )
    .unwrap();
    let file = fixture.file("changes.txt");
    let detail = fixture.detail(&file);
    fixture.act(&file, &detail, &detail["unstaged"][0], "stage");
    let staged = fixture.detail(&file);
    fixture.act(&file, &staged, &staged["staged"][0], "unstage");
    assert_eq!(git(&fixture.worktree, &["diff", "--cached"]), "");
    assert!(
        std::fs::read_to_string(path)
            .unwrap()
            .contains("line TWO\n")
    );
}

#[test]
fn commit_and_push_use_the_owned_reviewed_head() {
    let fixture = Fixture::new(0x112);
    let remote = fixture.root.path().join("remote.git");
    git(&fixture.repo, &["init", "--bare", remote.to_str().unwrap()]);
    git(
        &fixture.worktree,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let path = fixture.worktree.join("changes.txt");
    std::fs::write(&path, "reviewed change\n").unwrap();
    git(&fixture.worktree, &["add", "changes.txt"]);
    let before = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    let stale = fixture
        .service
        .review_action(&json!({
            "operationId": fixture.operation_id, "name": fixture.name,
            "operation": "commit", "message": "Stale change", "headCommit": "0".repeat(40),
        }))
        .unwrap_err();
    assert!(stale.contains("HEAD changed"), "{stale}");
    assert_eq!(git(&fixture.worktree, &["rev-parse", "HEAD"]), before);
    let reviewed_tree = fixture.file("changes.txt")["indexTree"].clone();
    let committed = fixture
        .service
        .review_action(&json!({
            "operationId": fixture.operation_id, "name": fixture.name,
            "operation": "commit", "message": "Reviewed change", "headCommit": before,
            "indexTree": reviewed_tree,
        }))
        .unwrap();
    let head = committed["headCommit"].as_str().unwrap().to_owned();
    assert_ne!(head, before);
    let branch = git(&fixture.worktree, &["branch", "--show-current"]);
    // Advance the mutable branch from a pre-push hook. The push must still
    // publish the reviewed OID named by the refspec, not this newer local HEAD.
    let unreviewed = git(
        &fixture.worktree,
        &[
            "commit-tree",
            &format!("{head}^{{tree}}"),
            "-p",
            &head,
            "-m",
            "Unreviewed concurrent commit",
        ],
    );
    let hook = PathBuf::from(git(
        &fixture.worktree,
        &["rev-parse", "--git-path", "hooks/pre-push"],
    ));
    let hook = if hook.is_absolute() {
        hook
    } else {
        fixture.worktree.join(hook)
    };
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nset -eu\ngit update-ref refs/heads/$(git symbolic-ref --short HEAD) {unreviewed}\n"
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&hook, permissions).unwrap();
    let pushed = fixture
        .service
        .review_action(&json!({
            "operationId": fixture.operation_id, "name": fixture.name,
            "operation": "push", "headCommit": head,
        }))
        .unwrap();
    assert_eq!(pushed["pushed"], json!(true));
    assert_eq!(
        git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]),
        head
    );
    assert_eq!(git(&fixture.worktree, &["rev-parse", "HEAD"]), unreviewed);
}

#[test]
fn unusual_names_binary_large_and_external_edit() {
    let fixture = Fixture::new(0x103);
    // A name that is not the record's never resolves.
    let error = fixture
        .service
        .files(&json!({"operationId": fixture.operation_id, "name": "hq-123456abcdef"}))
        .unwrap_err();
    assert!(error.contains("no owned worktree"), "{error}");
    let strange = fixture.worktree.join("space ü\nname.txt");
    std::fs::write(&strange, "updated\n").unwrap();
    let file = fixture.file("space ü\nname.txt");
    let detail = fixture.detail(&file);
    assert_eq!(detail["unstaged"].as_array().unwrap().len(), 1);
    // Another writer changes the file after review: the race is rejected and
    // the new content survives untouched.
    std::fs::write(&strange, "another agent changed it\n").unwrap();
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": file["id"],
            "revision": detail["revision"],
            "hunkId": detail["unstaged"][0]["id"],
            "operation": "stage",
        }))
        .unwrap_err();
    assert!(error.contains("changed"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&strange).unwrap(),
        "another agent changed it\n"
    );
    std::fs::write(fixture.worktree.join("binary.bin"), [0u8, 3, 4]).unwrap();
    assert!(fixture.detail(&fixture.file("binary.bin"))["binary"] == json!(true));
    std::fs::write(fixture.worktree.join("large.txt"), "x".repeat(600_000)).unwrap();
    assert!(fixture.detail(&fixture.file("large.txt"))["large"] == json!(true));
    git(
        &fixture.worktree,
        &["mv", "space ü\nname.txt", "renamed ü\nname.txt"],
    );
    let paths: Vec<String> = fixture
        .files()
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_owned())
        .collect();
    assert!(paths.contains(&"space ü\nname.txt".to_owned()));
    assert!(paths.contains(&"renamed ü\nname.txt".to_owned()));
}

#[test]
fn untracked_files_and_the_file_count_bound() {
    let fixture = Fixture::new(0x104);
    std::fs::write(
        fixture.worktree.join("new.txt"),
        "untracked work must be retained\n",
    )
    .unwrap();
    let detail = fixture.detail(&fixture.file("new.txt"));
    assert_eq!(detail["revision"], json!(""));
    assert_eq!(detail["unstaged"].as_array().unwrap().len(), 0);
    assert!(
        detail["summary"]
            .as_str()
            .unwrap()
            .contains("Untracked file")
    );
    for index in 0..100 {
        std::fs::write(
            fixture.worktree.join(format!("untracked-{index}.txt")),
            "fixture\n",
        )
        .unwrap();
    }
    let error = fixture.service.files(&fixture.request()).unwrap_err();
    assert!(error.contains("More than 100 changed files"), "{error}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("new.txt")).unwrap(),
        "untracked work must be retained\n"
    );
}

#[test]
fn missing_identifiers_and_fully_staged_files_refuse_actions() {
    let fixture = Fixture::new(0x105);
    let path = fixture.worktree.join("changes.txt");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("line 2\n", "line TWO\n"),
    )
    .unwrap();
    let file = fixture.file("changes.txt");
    let detail = fixture.detail(&file);
    // Unknown file and invalid action are rejected before any mutation.
    let error = fixture
        .service
        .detail(&json!({"operationId": fixture.operation_id, "name": fixture.name, "fileId": "missing"}))
        .unwrap_err();
    assert!(error.contains("Changed file is unavailable"), "{error}");
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": file["id"],
            "revision": detail["revision"],
            "hunkId": detail["unstaged"][0]["id"],
            "operation": "delete",
        }))
        .unwrap_err();
    assert!(error.contains("Invalid hunk action"), "{error}");
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": "missing",
            "revision": detail["revision"],
            "hunkId": "missing",
            "operation": "stage",
        }))
        .unwrap_err();
    assert!(error.contains("Unstaged file is unavailable"), "{error}");
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": file["id"],
            "revision": detail["revision"],
            "hunkId": "missing",
            "operation": "stage",
        }))
        .unwrap_err();
    assert!(error.contains("cannot be changed"), "{error}");
    assert_eq!(git(&fixture.worktree, &["diff", "--cached"]), "");
    // Once everything is staged, no unstaged hunk remains to act on.
    git(&fixture.worktree, &["add", "changes.txt"]);
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": fixture.file("changes.txt")["id"],
            "revision": "",
            "hunkId": "anything",
            "operation": "revert",
        }))
        .unwrap_err();
    assert!(error.contains("Unstaged file is unavailable"), "{error}");
}

#[test]
fn mode_only_changes_are_not_actionable() {
    let fixture = Fixture::new(0x106);
    let path = fixture.worktree.join("changes.txt");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("line 2\n", "line TWO\n"),
    )
    .unwrap();
    // A mode change disables every hunk in the same file.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = fixture.file("changes.txt");
    let detail = fixture.detail(&file);
    let hunks = detail["unstaged"].as_array().unwrap();
    assert!(!hunks.is_empty());
    assert!(hunks.iter().all(|hunk| hunk["actionable"] == json!(false)));
    let error = fixture
        .service
        .hunk_action(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": file["id"],
            "revision": detail["revision"],
            "hunkId": hunks[0]["id"],
            "operation": "revert",
        }))
        .unwrap_err();
    assert!(error.contains("cannot be changed"), "{error}");
    assert_eq!(git(&fixture.worktree, &["diff", "--cached"]), "");
}

#[test]
fn opens_a_deployed_provisioned_worktree_record() {
    let mut fixture = Fixture::new(0x107);
    // The record is provisioned by the DEPLOYED helper (create fails, as in
    // the lost-response case); the Rust service must read the v0.4.x record
    // format, reconcile it, and finish the lifecycle.
    let operation_id = "c".repeat(32);
    let worker_dir = env!("CARGO_MANIFEST_DIR").to_string() + "/../../workers";
    let script = fixture.root.path().join("provision.py");
    std::fs::write(
        &script,
        r#"import json, os, sys
from pathlib import Path
scope = {"__name__": "worktree_fixture"}
for name in ("worktrees.py", "provider_telemetry.py", "remote.py"):
    path = Path(os.environ["WORKER_DIR"]) / name
    exec(compile(path.read_text(), str(path), "exec"), scope)
scope["WORKTREE_ROOT"] = Path(os.environ["WORKTREE_ROOT"])
def fail(payload):
    raise RuntimeError("provider launch failed")
scope["create"] = fail
payload = json.loads(sys.argv[1])
try:
    result = scope["worktree_launch"](payload)
except RuntimeError as error:
    print(json.dumps({"create_failed": str(error)}))
    sys.exit(0)
print(json.dumps({"ok": True, "state": result["worktree"]["state"]}))
"#,
    )
    .unwrap();
    let payload = json!({
        "operationId": operation_id,
        "repository": fixture.repo.to_string_lossy(),
        "baseRef": "HEAD",
        "slug": "cross-version",
        "provider": "codex",
        "title": "Cross",
        "preset": null,
        "instructions": "",
    });
    let output = Command::new("python3")
        .arg(&script)
        .arg(payload.to_string())
        .env("WORKER_DIR", &worker_dir)
        .env("WORKTREE_ROOT", fixture.service.root())
        .output()
        .expect("python3 spawn");
    assert!(
        output.status.success(),
        "deployed provisioning failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reported: Value = serde_json::from_slice(&output.stdout).expect("provision report");
    assert_eq!(reported["create_failed"], json!("provider launch failed"));
    // The deployed helper left a `ready` record Rust can open.
    let record = fixture
        .service
        .load_record(&operation_id)
        .unwrap()
        .expect("deployed record");
    assert_eq!(record["state"], json!("ready"));
    let listed = fixture.service.list().unwrap();
    assert!(
        listed
            .iter()
            .any(|item| item["operationId"] == json!(operation_id)
                && item["status"]["owned"] == json!(true))
    );
    // Rust reconciles the same payload instead of replaying provisioning.
    let prepared = fixture.service.prepare(&payload).unwrap();
    assert_eq!(prepared["launched"], json!(false));
    // Finish the launch and review a diff in the deployed-provisioned tree.
    let name = prepared["name"].as_str().unwrap().to_owned();
    let worktree = PathBuf::from(prepared["worktree"]["path"].as_str().unwrap());
    fixture.operation_id = operation_id.clone();
    fixture.name = name.clone();
    fixture.worktree = worktree.clone();
    fixture.spawn_session();
    fixture
        .service
        .confirm(&json!({"operationId": operation_id, "name": name}))
        .unwrap();
    // A tracked modification gives the deployed-provisioned worktree a
    // reviewable hunk end to end.
    let mut changes = std::fs::read_to_string(worktree.join("changes.txt")).unwrap();
    changes.push_str("line 31 changed by review\n");
    std::fs::write(worktree.join("changes.txt"), &changes).unwrap();
    let request = json!({"operationId": operation_id, "name": name});
    let files = fixture.service.files(&request).unwrap();
    assert_eq!(files.as_array().unwrap().len(), 1);
    let detail = fixture
        .service
        .detail(&json!({"operationId": operation_id, "name": name, "fileId": files[0]["id"]}))
        .unwrap();
    assert_eq!(detail["unstaged"].as_array().unwrap().len(), 1);
    let reviewed = json!({
        "name": name, "operationId": operation_id, "fileId": files[0]["id"],
        "revision": detail["revision"], "path": "not-the-reviewed-file",
    });
    std::fs::write(worktree.join("untracked.txt"), "not a reviewed artifact\n").unwrap();
    let untracked = fixture
        .service
        .files(&request)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["untracked"] == true)
        .unwrap()["id"]
        .clone();
    let mut unreviewed = reviewed.clone();
    unreviewed["fileId"] = untracked;
    unreviewed["revision"] = json!("");
    assert!(fixture.service.inspect(&unreviewed).is_err());
    let artifact = fixture.service.inspect(&reviewed).unwrap();
    assert_eq!(artifact["path"], "changes.txt");
    assert_eq!(artifact["text"], changes);
    std::fs::write(worktree.join("changes.txt"), "changed after review\n").unwrap();
    assert!(
        fixture
            .service
            .inspect(&reviewed)
            .unwrap_err()
            .contains("diff changed")
    );
    std::fs::write(worktree.join("changes.txt"), changes).unwrap();
    fixture.act(&files[0], &detail, &detail["unstaged"][0], "stage");
    assert!(
        git(&worktree, &["diff", "--cached", "--", "changes.txt"])
            .contains("line 31 changed by review")
    );
}

#[test]
fn commit_requires_the_reviewed_index_tree_and_rejects_merge_heads() {
    let fixture = Fixture::new(0x120);
    std::fs::write(fixture.worktree.join("changes.txt"), "reviewed\n").unwrap();
    git(&fixture.worktree, &["add", "changes.txt"]);
    let reviewed_tree = fixture.file("changes.txt")["indexTree"].clone();
    let head = git(&fixture.worktree, &["rev-parse", "HEAD"]);
    // Simulate the active agent staging after the user's review snapshot.
    std::fs::write(fixture.worktree.join("unreviewed.txt"), "not reviewed\n").unwrap();
    git(&fixture.worktree, &["add", "unreviewed.txt"]);
    let error = fixture
        .service
        .review_action(&json!({
            "operationId": fixture.operation_id, "name": fixture.name,
            "operation": "commit", "message": "Reviewed", "headCommit": head,
            "indexTree": reviewed_tree,
        }))
        .unwrap_err();
    assert!(error.contains("index changed"), "{error}");
    assert_eq!(git(&fixture.worktree, &["rev-parse", "HEAD"]), head);

    let merge = Fixture::new(0x121);
    let original = git(&merge.worktree, &["branch", "--show-current"]);
    git(&merge.worktree, &["checkout", "-qb", "side"]);
    std::fs::write(merge.worktree.join("side.txt"), "side\n").unwrap();
    git(&merge.worktree, &["add", "side.txt"]);
    git(&merge.worktree, &["commit", "-qm", "Side"]);
    git(&merge.worktree, &["checkout", "-q", &original]);
    git(
        &merge.worktree,
        &["merge", "--no-ff", "side", "-m", "Merge"],
    );
    std::fs::write(merge.worktree.join("changes.txt"), "staged merge change\n").unwrap();
    git(&merge.worktree, &["add", "changes.txt"]);
    let merge_head = git(&merge.worktree, &["rev-parse", "HEAD"]);
    let merge_tree = merge.file("changes.txt")["indexTree"].clone();
    let error = merge
        .service
        .review_action(&json!({
            "operationId": merge.operation_id, "name": merge.name,
            "operation": "commit", "message": "Must not merge", "headCommit": merge_head,
            "indexTree": merge_tree,
        }))
        .unwrap_err();
    assert!(error.contains("Merge"), "{error}");
    assert_eq!(git(&merge.worktree, &["rev-parse", "HEAD"]), merge_head);
}

#[test]
fn glob_named_files_do_not_pull_another_files_hunks() {
    // `--` ends option parsing but not pathspec interpretation: without the
    // literal magic a star in the name also selects the plain file's diff,
    // and parse_diff merges every hunk in the output into one file.
    let fixture = Fixture::new(0x110);
    std::fs::write(fixture.worktree.join("a*.md"), "star original\n").unwrap();
    std::fs::write(fixture.worktree.join("ab.md"), "plain original\n").unwrap();
    git(&fixture.worktree, &["add", "."]);
    git(&fixture.worktree, &["commit", "-qm", "glob pair"]);
    std::fs::write(fixture.worktree.join("a*.md"), "star changed\n").unwrap();
    std::fs::write(fixture.worktree.join("ab.md"), "plain changed\n").unwrap();
    let base = json!({
        "operationId": fixture.operation_id,
        "name": fixture.name,
    });
    let files = fixture.service.files(&base).unwrap();
    let entries = files.as_array().unwrap();
    let star = entries
        .iter()
        .find(|entry| entry["path"].as_str() == Some("a*.md"))
        .expect("star entry");
    let detail = fixture
        .service
        .detail(&json!({
            "operationId": fixture.operation_id,
            "name": fixture.name,
            "fileId": star["id"],
        }))
        .unwrap();
    let text: String = detail["unstaged"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hunk| hunk["text"].as_str().unwrap())
        .collect();
    assert!(
        text.contains("star changed"),
        "the named file's hunk is missing"
    );
    assert!(
        !text.contains("plain changed"),
        "the glob pathspec pulled the plain file's hunk into the review"
    );
}
