//! GitHub bridge integration tests against a real temporary repository:
//! origin matching, closure evidence guards, and redacted failure modes.

use agentc2_core::github::{GhError, GhRunner, github_request};
use serde_json::json;
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;
use tempfile::TempDir;

/// Scripted `gh` runner; git commands execute for real inside the fixture repo.
struct BridgeRunner {
    responses: Mutex<BTreeMap<String, Result<String, String>>>,
    calls: Mutex<Vec<String>>,
}

impl BridgeRunner {
    fn new(entries: Vec<(String, Result<String, String>)>) -> Self {
        Self {
            responses: Mutex::new(entries.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl GhRunner for BridgeRunner {
    fn gh(&self, args: &[String]) -> Result<String, GhError> {
        let key = args.join(" ");
        self.calls.lock().unwrap().push(format!("gh {key}"));
        self.responses
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .unwrap_or_else(|| Err("GitHub request failed; check host gh authentication, repository access, and network".to_string()))
            .map_err(GhError::new)
    }
    fn git(&self, dir: &std::path::Path, args: &[&str]) -> Result<String, GhError> {
        let key = args.join(" ");
        self.calls.lock().unwrap().push(format!("git {key}"));
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .map_err(|error| GhError::new(error.to_string()))?;
        if !output.status.success() {
            return Err(GhError::new(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn fixture_repo(origin: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
            .status()
            .unwrap();
        assert!(status.success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["remote", "add", "origin", origin]);
    std::fs::write(dir.path().join("README.md"), "# fixture\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "fixture commit"]);
    dir
}

fn repo_head(dir: &TempDir) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn readiness_checks_origin_of_a_real_checkout() {
    let good = fixture_repo("https://github.com/owner/repo.git");
    let runner = BridgeRunner::new(vec![
        (
            "api user".into(),
            Ok(json!({"login": "fixture"}).to_string()),
        ),
        (
            "api repos/owner/repo".into(),
            Ok(json!({"full_name": "owner/repo", "default_branch": "main"}).to_string()),
        ),
    ]);
    let result = github_request(
        &json!({"repo": "owner/repo", "operation": "readiness", "repository": good.path().display().to_string()}),
        &runner,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.unwrap()["defaultBranch"], json!("main"));

    // A non-GitHub origin is rejected.
    let bad = fixture_repo("https://gitlab.com/owner/repo.git");
    let error = github_request(
        &json!({"repo": "owner/repo", "operation": "readiness", "repository": bad.path().display().to_string()}),
        &runner,
    )
    .unwrap_err();
    assert_eq!(
        error.message,
        "Selected checkout origin must match the GitHub repository"
    );

    // A case-mismatched origin still matches.
    let mixed = fixture_repo("https://github.com/Owner/Repo.git");
    let ok = github_request(
        &json!({"repo": "owner/repo", "operation": "readiness", "repository": mixed.path().display().to_string()}),
        &runner,
    );
    assert!(ok.is_ok());
}

#[test]
fn close_requires_evidence_commit_on_the_default_branch_and_unchanged_issue() {
    let dir = fixture_repo("https://github.com/owner/repo.git");
    let head = repo_head(&dir);
    let base = |extra: Vec<(String, Result<String, String>)>| {
        let mut entries = vec![
            (
                "api repos/owner/repo".to_string(),
                Ok(json!({"default_branch": "main"}).to_string()),
            ),
            (
                format!("api repos/owner/repo/compare/{head}...main"),
                Ok(json!({"status": "ahead"}).to_string()),
            ),
            (
                "issue view 52 --repo owner/repo --json number,state,updatedAt".to_string(),
                Ok(json!({"number": 52, "state": "OPEN", "updatedAt": "original"}).to_string()),
            ),
            (
                "issue close 52 --repo owner/repo --comment fixture".to_string(),
                Ok("".to_string()),
            ),
        ];
        entries.extend(extra);
        entries
    };
    let evidence =
        json!({"commit": head, "summary": "Verified resolution with tests on the default branch"});
    let payload = json!({
        "repo": "owner/repo", "operation": "close", "number": 52,
        "repository": dir.path().display().to_string(), "updatedAt": "original", "evidence": evidence,
    });

    // Success path: the close goes through gh issue close with a reviewed comment.
    let comment_prefix = format!(
        "issue close 52 --repo owner/repo --comment AgentC2 reviewed closure evidence: https://github.com/owner/repo/commit/{head}\n\n{}",
        evidence["summary"].as_str().unwrap()
    );
    let runner = BridgeRunner::new(base(vec![(comment_prefix, Ok("".to_string()))]));
    let result = github_request(&payload, &runner);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.unwrap()["state"], json!("CLOSED"));

    // A commit not on the default branch is rejected.
    let runner = BridgeRunner::new(vec![
        (
            "api repos/owner/repo".into(),
            Ok(json!({"default_branch": "main"}).to_string()),
        ),
        (
            format!("api repos/owner/repo/compare/{head}...main"),
            Ok(json!({"status": "behind"}).to_string()),
        ),
    ]);
    let error = github_request(&payload, &runner).unwrap_err();
    assert_eq!(
        error.message,
        "Evidence commit is not on the GitHub default branch"
    );

    // A changed issue (state or updatedAt) is rejected before closing.
    let runner = BridgeRunner::new(vec![
        (
            "api repos/owner/repo".into(),
            Ok(json!({"default_branch": "main"}).to_string()),
        ),
        (
            format!("api repos/owner/repo/compare/{head}...main"),
            Ok(json!({"status": "ahead"}).to_string()),
        ),
        (
            "issue view 52 --repo owner/repo --json number,state,updatedAt".into(),
            Ok(json!({"number": 52, "state": "CLOSED", "updatedAt": "original"}).to_string()),
        ),
    ]);
    let error = github_request(&payload, &runner).unwrap_err();
    assert_eq!(error.message, "Issue changed; refresh its closure evidence");
    assert!(
        !runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("issue close"))
    );

    // Invalid evidence (short SHA, missing summary) is rejected before any remote call.
    let bad_evidence = json!({"repo": "owner/repo", "operation": "close", "number": 52, "repository": dir.path().display().to_string(), "evidence": {"commit": "abc", "summary": "short"}});
    let runner = BridgeRunner::new(vec![]);
    let error = github_request(&bad_evidence, &runner).unwrap_err();
    assert_eq!(
        error.message,
        "Closure requires a full commit SHA and a reviewed evidence summary"
    );
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[test]
fn close_preflight_checks_every_guard_without_mutating() {
    let dir = fixture_repo("https://github.com/owner/repo.git");
    let head = repo_head(&dir);
    let runner = BridgeRunner::new(vec![
        (
            "api repos/owner/repo".into(),
            Ok(json!({"default_branch": "main"}).to_string()),
        ),
        (
            format!("api repos/owner/repo/compare/{head}...main"),
            Ok(json!({"status": "ahead"}).to_string()),
        ),
        (
            "issue view 52 --repo owner/repo --json number,state,updatedAt".into(),
            Ok(json!({"number": 52, "state": "OPEN", "updatedAt": "original"}).to_string()),
        ),
    ]);
    let result = github_request(
        &json!({
            "repo": "owner/repo",
            "operation": "close_preflight",
            "number": 52,
            "repository": dir.path().display().to_string(),
            "updatedAt": "original",
            "evidence": {"commit": head, "summary": "Reviewed regression evidence for preflight."},
        }),
        &runner,
    )
    .unwrap();
    assert_eq!(result["preflight"], json!(true));
    assert!(
        !runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("issue close")),
        "preflight must never close an issue"
    );
}

#[test]
fn repository_and_number_validation_precede_remote_calls() {
    let runner = BridgeRunner::new(vec![]);
    for repo in [
        "",
        ".owner/repo",
        "owner/",
        "owner/repo/extra",
        "ow ner/repo",
    ] {
        let error =
            github_request(&json!({"repo": repo, "operation": "readiness"}), &runner).unwrap_err();
        assert_eq!(error.message, "Use a GitHub owner/repository");
    }
    for number in [json!(0), json!(-1), json!(1e10), json!("52x"), json!(null)] {
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "close", "number": number}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Invalid issue or PR number");
    }
    assert!(
        runner.calls.lock().unwrap().is_empty(),
        "validation failures never reach the network"
    );
}
