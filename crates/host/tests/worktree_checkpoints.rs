//! Disposable Git/tmux regressions for non-destructive checkpoints and rollback.
#![cfg(target_os = "linux")]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use agentc2_core::worktree as wt;
use agentc2_host::worktree::Service;
use serde_json::{Value, json};

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

fn git_input(binary: &Path, dir: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let mut child = Command::new(binary)
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("git spawn");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("git output");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_bytes(binary: &Path, dir: &Path, args: &[&str]) -> Vec<u8> {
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
    output.stdout
}

struct Fixture {
    _root: tempfile::TempDir,
    repo: PathBuf,
    worktree: PathBuf,
    service: Service,
    request: Value,
    real_git: PathBuf,
    fail_restore: PathBuf,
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
        // real; a second fake git can inject one restore failure below.
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tmux = bin.join("tmux");
        std::fs::write(
            &tmux,
            r#"#!/bin/sh
case "$1" in
  has-session)
    case "$AGENTC2_TEST_TMUX_MODE" in
      missing|timeout) exit 1 ;;
      error) exit 2 ;;
    esac
    exit 0 ;;
  list-sessions)
    case "$AGENTC2_TEST_TMUX_MODE" in
      missing) printf 'no server running on /tmp/agentc2-fixture\n' >&2; exit 1 ;;
      error) printf 'fixture tmux failure\n' >&2; exit 2 ;;
      timeout) sleep 5 ;;
    esac
    printf '$1|%s\n' "$AGENTC2_TEST_NAME" ;;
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
        let fail_restore = root.path().join("fail-clean");
        let fake_git = bin.join("git");
        std::fs::write(
            &fake_git,
            r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = restore ] && [ -f "$AGENTC2_TEST_FAIL_RESTORE" ]; then
    rm -f "$AGENTC2_TEST_FAIL_RESTORE"
    printf 'fixture restore failure\n' >&2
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
        // Tests in this binary are serialized because the fixture controls
        // process-wide PATH, HOME, and tmux behavior.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("HOME", &home);
            std::env::set_var("AGENTC2_TEST_REAL_GIT", &real_git);
            std::env::set_var("AGENTC2_TEST_FAIL_RESTORE", &fail_restore);
            std::env::set_var("AGENTC2_TEST_TMUX_MODE", "ready");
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
            fail_restore,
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
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    std::fs::write(fixture.worktree.join("README.md"), "fixture\ncheckpoint\n").unwrap();
    std::fs::write(fixture.worktree.join("staged.txt"), "staged work\n").unwrap();
    git(&fixture.real_git, &fixture.worktree, &["add", "staged.txt"]);
    std::fs::write(fixture.worktree.join("untracked.txt"), "untracked work\n").unwrap();
    std::fs::write(fixture.worktree.join("ignored.txt"), "keep ignored\n").unwrap();
    let outside = fixture.repo.join("outside.txt");
    std::fs::write(&outside, "keep outside\n").unwrap();
    let before = fixture.status();
    let before_index = git(
        &fixture.real_git,
        &fixture.worktree,
        &["ls-files", "--stage"],
    );
    let before_cached = git(&fixture.real_git, &fixture.worktree, &["diff", "--cached"]);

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
    std::fs::write(fixture.worktree.join(".gitignore"), "new-ignored.txt\n").unwrap();
    std::fs::write(
        fixture.worktree.join("new-ignored.txt"),
        "keep new ignore\n",
    )
    .unwrap();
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
        "later untracked\n",
        "restore preserves untracked files instead of cleaning them"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("later.txt")).unwrap(),
        "safety copy\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("ignored.txt")).unwrap(),
        "keep ignored\n"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("new-ignored.txt")).unwrap(),
        "keep new ignore\n",
        "changing .gitignore must not make an ignored file cleanable"
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep outside\n");
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["ls-files", "--stage"]
        ),
        before_index
    );
    assert_eq!(
        git(&fixture.real_git, &fixture.worktree, &["diff", "--cached"]),
        before_cached
    );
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

    // Inject one Git restore failure. Restore must reapply the pre-restore
    // safety checkpoint rather than leaving a half-reset worktree.
    std::fs::write(fixture.worktree.join("README.md"), "recovery work\n").unwrap();
    std::fs::write(&fixture.fail_restore, "fail once").unwrap();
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

#[test]
fn checkpoint_mutations_require_live_ownership_proof() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    let original = std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap();
    for mode in ["missing", "error", "timeout"] {
        unsafe { std::env::set_var("AGENTC2_TEST_TMUX_MODE", mode) };
        let create_error = fixture
            .service
            .create_checkpoint(&fixture.request)
            .unwrap_err();
        assert!(
            create_error.contains("managed session") || create_error.contains("ownership"),
            "{mode}: {create_error}"
        );
        let restore_error = fixture
            .service
            .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
            .unwrap_err();
        assert!(
            restore_error.contains("managed session") || restore_error.contains("ownership"),
            "{mode}: {restore_error}"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
            original
        );
    }
    unsafe { std::env::set_var("AGENTC2_TEST_TMUX_MODE", "ready") };
    assert_eq!(
        fixture
            .service
            .checkpoints(&fixture.request)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1,
        "failed mutations must not create safety checkpoints"
    );
}

#[test]
fn checkpoint_list_is_read_only_and_ref_symlinks_fail_closed() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let locks = fixture.service.root().join("locks");
    assert!(!locks.exists());
    let listed = agentc2_host::worktree_remote::serve(
        agentc2_host::worktree_remote::protocol(),
        "checkpoints",
        serde_json::to_vec(&fixture.request).unwrap().as_slice(),
    );
    assert!(listed.get("error").is_none(), "{listed}");
    assert!(listed["result"].is_array(), "{listed}");
    assert!(!locks.exists(), "listing must not create a lock directory");

    let common = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let outside = fixture.repo.join("outside-refs");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, Path::new(&common).join("refs/agentc2")).unwrap();
    let error = fixture
        .service
        .create_checkpoint(&fixture.request)
        .unwrap_err();
    assert!(error.contains("redirection is unsafe"), "{error}");
    assert!(!outside.join("checkpoints").exists());
}

#[test]
fn checkpoint_restore_preserves_collisions_and_rejects_symlinked_worktrees() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["rm", "--cached", "README.md"],
    );
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap_err();
    assert!(error.contains("untracked or ignored"), "{error}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "fixture\n"
    );
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["reset", "-q", "HEAD", "--", "README.md"],
    );

    let real = fixture.worktree.with_extension("real");
    std::fs::rename(&fixture.worktree, &real).unwrap();
    std::os::unix::fs::symlink(&real, &fixture.worktree).unwrap();
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap_err();
    assert!(!error.is_empty());
    assert_eq!(
        std::fs::read_to_string(real.join("README.md")).unwrap(),
        "fixture\n"
    );
    let refs = git(
        &fixture.real_git,
        &real,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/agentc2/checkpoints",
        ],
    );
    assert_eq!(
        refs.lines().count(),
        1,
        "failed restores write no safety ref"
    );
}

#[test]
fn legacy_tree_only_checkpoint_fails_closed() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let head = git(&fixture.real_git, &fixture.worktree, &["rev-parse", "HEAD"]);
    let tree = git(&fixture.real_git, &fixture.worktree, &["write-tree"]);
    let index = git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            "AgentC2 checkpoint index",
        ],
    );
    let commit = git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-p",
            &index,
            "-m",
            "AgentC2 checkpoint: Legacy",
        ],
    );
    let operation = fixture.request["operationId"].as_str().unwrap();
    let id = "f".repeat(32);
    git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "update-ref",
            "--no-deref",
            &format!("refs/agentc2/checkpoints/{operation}/{id}"),
            &commit,
        ],
    );
    std::fs::write(fixture.worktree.join("README.md"), "do not lose\n").unwrap();
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", json!(id)))
        .unwrap_err();
    assert!(error.contains("index snapshot is unsupported"), "{error}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "do not lose\n"
    );
}

#[test]
fn checkpoint_rejects_unsupported_index_states_without_writes() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    let restore = || {
        fixture
            .service
            .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
    };

    std::fs::write(fixture.worktree.join("ita.txt"), "intent\n").unwrap();
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["add", "-N", "ita.txt"],
    );
    let error = fixture
        .service
        .create_checkpoint(&fixture.request)
        .unwrap_err();
    assert!(error.contains("intent-to-add"), "{error}");
    assert!(restore().unwrap_err().contains("intent-to-add"));
    git(&fixture.real_git, &fixture.worktree, &["reset", "-q"]);
    std::fs::remove_file(fixture.worktree.join("ita.txt")).unwrap();

    std::fs::write(fixture.worktree.join("skip.txt"), "skip\n").unwrap();
    git(&fixture.real_git, &fixture.worktree, &["add", "skip.txt"]);
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["update-index", "--skip-worktree", "skip.txt"],
    );
    let error = fixture
        .service
        .create_checkpoint(&fixture.request)
        .unwrap_err();
    assert!(error.contains("skip-worktree"), "{error}");
    assert!(restore().unwrap_err().contains("skip-worktree"));
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["update-index", "--no-skip-worktree", "skip.txt"],
    );
    git(&fixture.real_git, &fixture.worktree, &["reset", "-q"]);
    std::fs::remove_file(fixture.worktree.join("skip.txt")).unwrap();

    let oid = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", "HEAD:README.md"],
    );
    git_input(
        &fixture.real_git,
        &fixture.worktree,
        &["update-index", "--index-info"],
        &format!(
            "100644 {oid} 1\tconflict.txt\n100644 {oid} 2\tconflict.txt\n100644 {oid} 3\tconflict.txt\n"
        ),
    );
    let error = fixture
        .service
        .create_checkpoint(&fixture.request)
        .unwrap_err();
    assert!(error.contains("unmerged"), "{error}");
    assert!(restore().unwrap_err().contains("unmerged"));
    assert_eq!(
        fixture
            .service
            .checkpoints(&fixture.request)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn checkpoint_restore_rejects_file_directory_and_symlink_collisions() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for case in [
        "tracked-file-untracked-directory",
        "tracked-descendant-untracked-file",
        "tracked-descendant-untracked-nested-repo",
        "tracked-symlink-untracked-directory",
        "tracked-descendant-untracked-symlink",
    ] {
        let fixture = Fixture::new();
        match case {
            "tracked-file-untracked-directory" => {
                let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["rm", "--cached", "README.md"],
                );
                std::fs::remove_file(fixture.worktree.join("README.md")).unwrap();
                std::fs::create_dir(fixture.worktree.join("README.md")).unwrap();
                std::fs::write(fixture.worktree.join("README.md/untracked.txt"), "keep\n").unwrap();
                let error = fixture
                    .service
                    .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
                    .unwrap_err();
                assert!(error.contains("untracked or ignored"), "{case}: {error}");
                assert_eq!(
                    std::fs::read_to_string(fixture.worktree.join("README.md/untracked.txt"))
                        .unwrap(),
                    "keep\n"
                );
            }
            "tracked-descendant-untracked-file" => {
                std::fs::create_dir(fixture.worktree.join("nested")).unwrap();
                std::fs::write(fixture.worktree.join("nested/tracked.txt"), "tracked\n").unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["add", "nested/tracked.txt"],
                );
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["commit", "-qm", "Nested"],
                );
                let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["rm", "--cached", "nested/tracked.txt"],
                );
                std::fs::remove_file(fixture.worktree.join("nested/tracked.txt")).unwrap();
                std::fs::remove_dir(fixture.worktree.join("nested")).unwrap();
                std::fs::write(fixture.worktree.join("nested"), "keep ancestor\n").unwrap();
                let error = fixture
                    .service
                    .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
                    .unwrap_err();
                assert!(error.contains("untracked or ignored"), "{case}: {error}");
                assert_eq!(
                    std::fs::read_to_string(fixture.worktree.join("nested")).unwrap(),
                    "keep ancestor\n"
                );
            }
            "tracked-descendant-untracked-nested-repo" => {
                std::fs::create_dir(fixture.worktree.join("nested")).unwrap();
                std::fs::write(fixture.worktree.join("nested/tracked.txt"), "tracked\n").unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["add", "nested/tracked.txt"],
                );
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["commit", "-qm", "Nested"],
                );
                let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["rm", "-qr", "nested"],
                );
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["init", "-q", "nested"],
                );
                std::fs::create_dir_all(fixture.worktree.join("nested/nested")).unwrap();
                std::fs::write(
                    fixture.worktree.join("nested/nested/tracked.txt"),
                    "inner nested\n",
                )
                .unwrap();
                std::fs::write(fixture.worktree.join("nested/tracked.txt"), "inner root\n")
                    .unwrap();
                assert_eq!(
                    git(
                        &fixture.real_git,
                        &fixture.worktree,
                        &["ls-files", "--others"]
                    ),
                    "nested/"
                );
                let error = fixture
                    .service
                    .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
                    .unwrap_err();
                assert!(error.contains("untracked or ignored"), "{case}: {error}");
                assert_eq!(
                    std::fs::read_to_string(fixture.worktree.join("nested/nested/tracked.txt"))
                        .unwrap(),
                    "inner nested\n"
                );
                assert_eq!(
                    std::fs::read_to_string(fixture.worktree.join("nested/tracked.txt")).unwrap(),
                    "inner root\n"
                );
            }
            "tracked-symlink-untracked-directory" => {
                std::os::unix::fs::symlink("README.md", fixture.worktree.join("link")).unwrap();
                git(&fixture.real_git, &fixture.worktree, &["add", "link"]);
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["commit", "-qm", "Symlink"],
                );
                let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["rm", "--cached", "link"],
                );
                std::fs::remove_file(fixture.worktree.join("link")).unwrap();
                std::fs::create_dir(fixture.worktree.join("link")).unwrap();
                std::fs::write(fixture.worktree.join("link/untracked.txt"), "keep\n").unwrap();
                let error = fixture
                    .service
                    .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
                    .unwrap_err();
                assert!(error.contains("untracked or ignored"), "{case}: {error}");
                assert_eq!(
                    std::fs::read_to_string(fixture.worktree.join("link/untracked.txt")).unwrap(),
                    "keep\n"
                );
            }
            "tracked-descendant-untracked-symlink" => {
                std::fs::create_dir(fixture.worktree.join("nested")).unwrap();
                std::fs::write(fixture.worktree.join("nested/tracked.txt"), "tracked\n").unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["add", "nested/tracked.txt"],
                );
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["commit", "-qm", "Nested"],
                );
                let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
                git(
                    &fixture.real_git,
                    &fixture.worktree,
                    &["rm", "--cached", "nested/tracked.txt"],
                );
                std::fs::remove_file(fixture.worktree.join("nested/tracked.txt")).unwrap();
                std::fs::remove_dir(fixture.worktree.join("nested")).unwrap();
                std::os::unix::fs::symlink("README.md", fixture.worktree.join("nested")).unwrap();
                let error = fixture
                    .service
                    .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
                    .unwrap_err();
                assert!(error.contains("untracked or ignored"), "{case}: {error}");
                assert!(
                    std::fs::symlink_metadata(fixture.worktree.join("nested"))
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(
            fixture
                .service
                .checkpoints(&fixture.request)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1,
            "{case}: a blocked restore must not write a safety checkpoint"
        );
    }
}

#[test]
fn empty_checkpoint_restores_with_empty_live_index() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    git(&fixture.real_git, &fixture.worktree, &["rm", "-qr", "."]);
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["ls-files", "--stage"]
        ),
        ""
    );
    fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap();
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["ls-files", "--stage"]
        ),
        ""
    );
}

#[test]
fn empty_safety_checkpoint_rolls_back_failed_restore() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    git(&fixture.real_git, &fixture.worktree, &["rm", "-qr", "."]);
    std::fs::write(&fixture.fail_restore, "fail once").unwrap();
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap_err();
    assert!(error.contains("safety checkpoint"), "{error}");
    assert!(!error.contains("could not be reapplied"), "{error}");
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["ls-files", "--stage"]
        ),
        ""
    );
}

#[test]
fn checkpoint_requires_a_single_link_to_the_git_index() {
    let _guard = TEST_LOCK.lock().unwrap();
    let fixture = Fixture::new();
    let index = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", "--git-path", "index"],
    );
    std::fs::hard_link(&index, fixture._root.path().join("another-index-link")).unwrap();

    let error = fixture
        .service
        .create_checkpoint(&fixture.request)
        .unwrap_err();
    assert!(error.contains("index is unsafe"), "{error}");
    assert_eq!(
        fixture.service.checkpoints(&fixture.request).unwrap(),
        json!([])
    );
}

#[test]
fn checkpoint_index_blob_is_gc_reachable_and_restorable() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    std::fs::write(fixture.worktree.join("README.md"), "checkpoint\n").unwrap();
    git(&fixture.real_git, &fixture.worktree, &["add", "README.md"]);
    let index = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let before = std::fs::read(&index).unwrap();
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    let commit = created["commit"].as_str().unwrap();
    let index_commit = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", &format!("{commit}^2")],
    );
    let message = git(
        &fixture.real_git,
        &fixture.worktree,
        &["show", "-s", "--format=%B", &index_commit],
    );
    let blob = message
        .lines()
        .find_map(|line| line.strip_prefix("AgentC2-Index-Blob: "))
        .unwrap()
        .to_owned();
    let operation = fixture.request["operationId"].as_str().unwrap();
    let id = created["id"].as_str().unwrap();
    let index_reference = format!("refs/agentc2/checkpoint-index/{operation}/{id}");
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["rev-parse", &index_reference],
        ),
        blob
    );
    git(
        &fixture.real_git,
        &fixture.repo,
        &["gc", "--prune=now", "--quiet"],
    );
    assert_eq!(
        git_bytes(
            &fixture.real_git,
            &fixture.worktree,
            &["cat-file", "blob", &blob],
        ),
        before,
        "GC must retain the exact index bytes, not just the commit message"
    );
    std::fs::write(fixture.worktree.join("README.md"), "later\n").unwrap();
    fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "checkpoint\n"
    );
}

#[test]
fn malformed_referenced_index_blob_never_replaces_live_index() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    let head = git(&fixture.real_git, &fixture.worktree, &["rev-parse", "HEAD"]);
    let tree = git(&fixture.real_git, &fixture.worktree, &["write-tree"]);
    let malformed = git_input(
        &fixture.real_git,
        &fixture.worktree,
        &["hash-object", "-w", "--stdin"],
        "not a Git index\n",
    );
    let index_message = format!("AgentC2 checkpoint index\n\nAgentC2-Index-Blob: {malformed}");
    let index_commit = git(
        &fixture.real_git,
        &fixture.worktree,
        &["commit-tree", &tree, "-p", &head, "-m", &index_message],
    );
    let commit = git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-p",
            &index_commit,
            "-m",
            "AgentC2 checkpoint: malformed",
        ],
    );
    let operation = fixture.request["operationId"].as_str().unwrap();
    let id = "e".repeat(32);
    git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "update-ref",
            "--no-deref",
            &format!("refs/agentc2/checkpoints/{operation}/{id}"),
            &commit,
        ],
    );
    let index = git(
        &fixture.real_git,
        &fixture.worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    );
    let before = std::fs::read(&index).unwrap();
    std::fs::write(fixture.worktree.join("README.md"), "do not lose\n").unwrap();
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", json!(id)))
        .unwrap_err();
    assert!(error.contains("index snapshot is unsupported"), "{error}");
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert!(
        !Path::new(&index)
            .parent()
            .unwrap()
            .join("index.lock")
            .exists()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("README.md")).unwrap(),
        "do not lose\n"
    );
    assert_eq!(
        fixture
            .service
            .checkpoints(&fixture.request)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1,
        "validation must fail before a safety checkpoint or restore"
    );
}

#[test]
fn checkpoint_restore_rejects_replacing_a_live_submodule() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    // Take a checkpoint while "module" is still a regular file.
    std::fs::write(fixture.worktree.join("module"), "regular file\n").unwrap();
    git(&fixture.real_git, &fixture.worktree, &["add", "module"]);
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["commit", "-qm", "Module file"],
    );
    let created = fixture.service.create_checkpoint(&fixture.request).unwrap();
    // Replace the live path with a submodule (gitlink) index entry. The
    // checkpoint above still holds a regular file there, and
    // `ls-files --others` never lists gitlink contents, so only the staged
    // mode reveals the collision; a forced checkout would otherwise remove a
    // populated submodule's working tree.
    let head = git(&fixture.real_git, &fixture.worktree, &["rev-parse", "HEAD"]);
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["rm", "-q", "--cached", "module"],
    );
    std::fs::remove_file(fixture.worktree.join("module")).unwrap();
    git(
        &fixture.real_git,
        &fixture.worktree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},module"),
        ],
    );
    git(
        &fixture.real_git,
        &fixture.worktree,
        &["commit", "-qm", "Submodule placeholder"],
    );
    let error = fixture
        .service
        .restore_checkpoint(&fixture.with("checkpointId", created["id"].clone()))
        .unwrap_err();
    assert!(error.contains("replace a submodule"), "{error}");
    // The gitlink entry survives and no destructive write happened.
    assert_eq!(
        git(
            &fixture.real_git,
            &fixture.worktree,
            &["ls-files", "--stage", "--", "module"]
        ),
        format!("160000 {head} 0\tmodule")
    );
}
