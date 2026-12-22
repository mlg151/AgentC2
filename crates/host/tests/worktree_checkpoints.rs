//! Disposable Git/tmux regressions for non-destructive checkpoints and rollback.
#![cfg(target_os = "linux")]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use agentc2_core::worktree as wt;
use agentc2_host::worktree::Service;
use serde_json::{Value, json};

fn git(binary: &Path, dir: &Path, args: &[&str]) -> String {
    let output = Command::new(binary)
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

struct Fixture {
    _root: tempfile::TempDir,
    repo: PathBuf,
    worktree: PathBuf,
    service: Service,
    request: Value,
    real_git: PathBuf,
    fail_clean: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repository");
        let home = root.path().join("home");
        let owned = home.join(".cache/agent-hq/worktrees");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir_all(&owned).unwrap();
        let real_git = std::env::var_os("AGENTC2_TEST_REAL_GIT")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .map(|directory| directory.join("git"))
                    .find(|path| path.is_file())
            })
            .expect("git fixture");
        git(&real_git, &repo, &["init", "-q"]);
        git(
            &real_git,
            &repo,
            &["config", "user.name", "AgentC2 fixture"],
        );
        git(
            &real_git,
            &repo,
            &["config", "user.email", "fixture@example.invalid"],
        );
        std::fs::write(repo.join("README.md"), "fixture\n").unwrap();
        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&real_git, &repo, &["add", "."]);
        git(&real_git, &repo, &["commit", "-qm", "Base"]);
        let repository = repo.canonicalize().unwrap();
        let operation = "a".repeat(32);
        let derived = wt::derive(&owned, &operation, &repository.to_string_lossy(), "task");
        std::fs::create_dir_all(derived.path.parent().unwrap()).unwrap();
        let base = git(&real_git, &repo, &["rev-parse", "HEAD"]);
        git(
            &real_git,
            &repo,
            &[
                "worktree",
                "add",
                "--no-track",
                "-b",
                &derived.branch,
                &derived.path.to_string_lossy(),
                &base,
            ],
        );
        let service = Service::open(owned);
        let record = json!({
            "operationId": operation,
            "repository": repository.to_string_lossy(),
            "baseRef": "HEAD",
            "baseCommit": base,
            "branch": derived.branch,
            "path": derived.path.to_string_lossy(),
            "name": derived.name,
            "state": "launched",
            "slug": "task",
        });
        service.save_record(&record).unwrap();
        let request = json!({"operationId": operation, "name": derived.name});
        // The fake tmux only reports this exact managed session. Git remains
        // real; a second fake git can inject one clean failure below.
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tmux = bin.join("tmux");
        std::fs::write(
            &tmux,
            r#"#!/bin/sh
case "$1" in
  has-session) exit 0 ;;
  list-sessions) printf '$1|%s\n' "$AGENTC2_TEST_NAME" ;;
  show-options)
    case "$5" in
      @hq_worktree) printf '%s\n' "$AGENTC2_TEST_OPERATION" ;;
      @hq_cwd) printf '%s\n' "$AGENTC2_TEST_WORKTREE" ;;
    esac ;;
  -V) printf 'tmux fixture\n' ;;
esac
"#,
        )
        .unwrap();
        let fail_clean = root.path().join("fail-clean");
        let fake_git = bin.join("git");
        std::fs::write(
            &fake_git,
            r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = clean ] && [ -f "$AGENTC2_TEST_FAIL_CLEAN" ]; then
    rm -f "$AGENTC2_TEST_FAIL_CLEAN"
    printf 'fixture clean failure\n' >&2
    exit 1
  fi
done
exec "$AGENTC2_TEST_REAL_GIT" "$@"
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        for executable in [&tmux, &fake_git] {
            std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // This integration-test binary has one test; restore the process
        // environment through the guard at the end of the test.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("HOME", &home);
            std::env::set_var("AGENTC2_TEST_REAL_GIT", &real_git);
            std::env::set_var("AGENTC2_TEST_FAIL_CLEAN", &fail_clean);
            std::env::set_var(
                "AGENTC2_TEST_OPERATION",
                request["operationId"].as_str().unwrap(),
            );
            std::env::set_var("AGENTC2_TEST_NAME", request["name"].as_str().unwrap());
            std::env::set_var(
                "AGENTC2_TEST_WORKTREE",
                derived.path.to_string_lossy().as_ref(),
            );
        }
        Self {
            _root: root,
            repo,
            worktree: derived.path,
            service,
            request,
            real_git,
            fail_clean,
        }
    }

    fn status(&self) -> String {
        git(&self.real_git, &self.worktree, &["status", "--porcelain"])
    }

    fn with(&self, key: &str, value: Value) -> Value {
        let mut payload = self.request.clone();
        payload[key] = value;
        payload
    }
}

#[test]
fn checkpoints_preserve_dirty_state_ignored_files_and_recovery() {
    let fixture = Fixture::new();
    std::fs::write(fixture.worktree.join("README.md"), "fixture\ncheckpoint\n").unwrap();
    std::fs::write(fixture.worktree.join("staged.txt"), "staged work\n").unwrap();
    git(&fixture.real_git, &fixture.worktree, &["add", "staged.txt"]);
    std::fs::write(fixture.worktree.join("untracked.txt"), "untracked work\n").unwrap();
    std::fs::write(fixture.worktree.join("ignored.txt"), "keep ignored\n").unwrap();
    let outside = fixture.repo.join("outside.txt");
    std::fs::write(&outside, "keep outside\n").unwrap();
    let before = fixture.status();

    let created = fixture
        .service
        .create_checkpoint(&fixture.with("summary", json!("  Before   agent turn  ")))
        .unwrap();
    assert_eq!(
        fixture.status(),
        before,
        "creation must not touch the real index"
    );
    assert_eq!(created["summary"], "Before agent turn");
    assert!(created["createdAt"].as_str().unwrap().ends_with('Z'));
    let listed = fixture.service.checkpoints(&fixture.request).unwrap();
    assert_eq!(listed[0]["id"], created["id"]);
    assert_eq!(listed[0]["summary"], "Before agent turn");

    std::fs::write(fixture.worktree.join("README.md"), "later work\n").unwrap();
    std::fs::write(fixture.worktree.join("untracked.txt"), "later untracked\n").unwrap();
    std::fs::write(fixture.worktree.join("later.txt"), "safety copy\n").unwrap();
    let restored = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap();
    assert_eq!(restored["restored"], created["id"]);
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "fixture\ncheckpoint\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("untracked.txt")).unwrap(),
        "untracked work\n"
    );
    assert!(!fixture.worktree.join("later.txt").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("ignored.txt")).unwrap(),
        "keep ignored\n"
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep outside\n");
    assert_eq!(fixture.status(), before);
    let safety = restored["safetyCheckpoint"].as_str().unwrap();
    assert!(
        fixture
            .service
            .checkpoints(&fixture.request)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == safety)
    );

    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", json!("bad")))
        .unwrap_err();
    assert_eq!(error, "Invalid checkpoint ID");

    // Inject one Git clean failure. Restore must reapply the pre-restore
    // safety checkpoint rather than leaving a half-reset worktree.
    std::fs::write(fixture.worktree.join("README.md"), "recovery work\n").unwrap();
    std::fs::write(&fixture.fail_clean, "fail once").unwrap();
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap_err();
    assert!(error.contains("safety checkpoint"), "{error}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "recovery work\n"
    );
    assert!(
        fixture
            .service
            .checkpoints(&fixture.request)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["summary"]
                .as_str()
                .unwrap()
                .starts_with("Before restore "))
    );

    // Exercise the actual SSH host entry point and its narrowed Landlock
    // rules, not just the unsandboxed local service.
    std::fs::write(
        fixture.worktree.join("README.md"),
        "before remote restore\n",
    )
    .unwrap();
    let remote_create = agentc2_host::worktree_remote::serve(
        agentc2_host::worktree_remote::protocol(),
        "checkpoint-create",
        serde_json::to_vec(&fixture.with("summary", json!("Remote sandbox checkpoint")))
            .unwrap()
            .as_slice(),
    );
    assert!(remote_create.get("error").is_none(), "{remote_create}");
    let remote_id = remote_create["result"]["id"].as_str().unwrap();
    std::fs::write(fixture.worktree.join("README.md"), "after remote restore\n").unwrap();
    let remote_restore = agentc2_host::worktree_remote::serve(
        agentc2_host::worktree_remote::protocol(),
        "checkpoint-restore",
        serde_json::to_vec(&fixture.with("checkpointId", json!(remote_id)))
            .unwrap()
            .as_slice(),
    );
    assert!(remote_restore.get("error").is_none(), "{remote_restore}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "before remote restore\n"
    );
}
