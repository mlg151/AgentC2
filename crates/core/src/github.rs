//! Host-scoped GitHub CLI bridge (Rust port of `electron/github.py`).
//!
//! Credentials remain in the host's authenticated `gh` environment. Commands
//! use argv arrays, explicit repository scope, and redacted error messages.
//! The runner is injected so tests (and the desktop's host transport) can
//! drive the exact validation and recheck rules without a live GitHub.

use serde_json::{Value, json};
use std::path::Path;

/// Runs one host command. `gh` calls carry JSON output expectations by
/// returning stdout; `git` calls are used for origin/commit checks.
pub trait GhRunner: Send + Sync {
    /// Run `gh <args...>` with the deployed environment
    /// (GH_HOST=github.com, GH_PROMPT_DISABLED=1, GH_PAGER=cat).
    fn gh(&self, args: &[String]) -> Result<String, GhError>;
    /// Run `git -C <dir> <args...>`.
    fn git(&self, dir: &Path, args: &[&str]) -> Result<String, GhError>;
}

#[derive(Clone, Debug)]
pub struct GhError {
    pub message: String,
}

impl GhError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GhError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GhError {}

const MAX_RESPONSE_BYTES: usize = 500_000;

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if owner.is_empty() || name.is_empty() || repo.contains('/') && repo.split('/').count() != 2 {
        return false;
    }
    let segment_ok = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
    };
    segment_ok(owner) && segment_ok(name)
}

fn issue_number(value: &Value) -> Result<String, GhError> {
    let Some(number) = value.as_i64() else {
        return Err(GhError::new("Invalid issue or PR number"));
    };
    if number <= 0 || number >= 1_000_000_000 {
        return Err(GhError::new("Invalid issue or PR number"));
    }
    Ok(number.to_string())
}

fn gh_json(runner: &dyn GhRunner, args: &[String]) -> Result<Value, GhError> {
    let stdout = runner.gh(args)?;
    if stdout.len() > MAX_RESPONSE_BYTES {
        return Err(GhError::new(
            "GitHub response is too large; narrow the query",
        ));
    }
    serde_json::from_str(&stdout).map_err(|_| {
        GhError::new(
            "GitHub request failed; check host gh authentication, repository access, and network",
        )
    })
}

fn parse_issue_input(repo: &str, issue: &Value) -> Result<String, GhError> {
    if let Some(text) = issue.as_str() {
        // A full issue URL must belong to the selected repository.
        if let Some((owner_repo, number)) = text
            .strip_prefix("https://github.com/")
            .and_then(|rest| rest.split_once("/issues/"))
        {
            if !owner_repo.eq_ignore_ascii_case(repo) {
                return Err(GhError::new("Issue URL belongs to another repository"));
            }
            if !number.chars().all(|c| c.is_ascii_digit()) || number.is_empty() {
                return Err(GhError::new("Invalid issue or PR number"));
            }
            return Ok(number.to_string());
        }
        let trimmed = text.strip_prefix('#').unwrap_or(text);
        if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
            let number: i64 = trimmed
                .parse()
                .map_err(|_| GhError::new("Invalid issue or PR number"))?;
            return issue_number(&json!(number));
        }
        return Err(GhError::new("Invalid issue or PR number"));
    }
    issue_number(issue)
}

/// Deployed `github_request(payload)` with an injected command runner.
pub fn github_request(payload: &Value, runner: &dyn GhRunner) -> Result<Value, GhError> {
    let repo = payload
        .get("repo")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !valid_repo(repo) {
        return Err(GhError::new("Use a GitHub owner/repository"));
    }
    let operation = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match operation {
        "readiness" => {
            if let Some(repository) = payload.get("repository").and_then(Value::as_str) {
                let path = Path::new(repository);
                if !repository.starts_with('/') && !path.is_absolute() {
                    return Err(GhError::new("Choose an absolute repository path"));
                }
                let origin = runner.git(path, &["remote", "get-url", "origin"])?;
                let remote = origin.trim().trim_end_matches(".git").to_string();
                let captured = [
                    "https://github.com/",
                    "git@github.com:",
                    "ssh://git@github.com/",
                ]
                .iter()
                .filter_map(|prefix| remote.strip_prefix(prefix))
                .next();
                let matches = captured
                    .map(|value| value.eq_ignore_ascii_case(repo))
                    .unwrap_or(false);
                if captured.is_none() || !matches {
                    return Err(GhError::new(
                        "Selected checkout origin must match the GitHub repository",
                    ));
                }
            }
            let identity = gh_json(runner, &["api".into(), "user".into()])?;
            let repository = gh_json(runner, &["api".into(), format!("repos/{repo}")])?;
            Ok(json!({
                "login": identity["login"].clone(),
                "repo": repository["full_name"].clone(),
                "defaultBranch": repository["default_branch"].clone(),
                "permissions": repository.get("permissions").cloned().unwrap_or(json!({})),
            }))
        }
        "issue" => {
            let issue = parse_issue_input(repo, payload.get("issue").unwrap_or(&Value::Null))?;
            gh_json(
                runner,
                &[
                    "issue".into(),
                    "view".into(),
                    issue,
                    "--repo".into(),
                    repo.into(),
                    "--json".into(),
                    "number,title,body,url,state,updatedAt,labels".into(),
                ],
            )
        }
        "issues" => {
            let query = payload
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("is:open is:issue");
            if query.len() > 500 || query.contains('\0') {
                return Err(GhError::new("Invalid issue filter"));
            }
            gh_json(
                runner,
                &[
                    "issue".into(),
                    "list".into(),
                    "--repo".into(),
                    repo.into(),
                    "--search".into(),
                    query.into(),
                    "--limit".into(),
                    "100".into(),
                    "--json".into(),
                    "number,title,body,url,state,updatedAt,labels".into(),
                ],
            )
        }
        "pr" | "ready" => {
            let pr_number = issue_number(payload.get("number").unwrap_or(&Value::Null))?;
            let expected_branch = if operation == "ready" {
                Some(
                    payload
                        .get("expectedBranch")
                        .and_then(Value::as_str)
                        .filter(|branch| !branch.is_empty() && !branch.contains('\0'))
                        .ok_or_else(|| {
                            GhError::new("A mission branch is required to mark a PR ready")
                        })?,
                )
            } else {
                None
            };
            if operation == "ready" {
                let head_commit = payload
                    .get("headCommit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if head_commit.len() < 40
                    || head_commit.len() > 64
                    || !head_commit
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                {
                    return Err(GhError::new("Invalid PR head commit"));
                }
            }
            let mut pr = gh_json(
                runner,
                &[
                    "pr".into(), "view".into(), pr_number.clone(),
                    "--repo".into(), repo.into(),
                    "--json".into(),
                    "number,title,url,state,isDraft,headRefOid,headRefName,baseRefName,reviewDecision,statusCheckRollup".into(),
                ],
            )?;
            if operation == "ready" {
                let head_commit = payload
                    .get("headCommit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let head_matches = pr["headRefOid"].as_str() == Some(head_commit);
                let state_open = pr["state"].as_str() == Some("OPEN");
                let branch_matches = match expected_branch {
                    Some(branch) => pr["headRefName"].as_str() == Some(branch),
                    None => true,
                };
                if !head_matches || !state_open || !branch_matches {
                    return Err(GhError::new(
                        "PR changed; refresh and review its current head",
                    ));
                }
                if pr["isDraft"].as_bool().unwrap_or(false) {
                    runner.gh(&[
                        "pr".into(),
                        "ready".into(),
                        pr_number.clone(),
                        "--repo".into(),
                        repo.into(),
                    ])?;
                    pr.as_object_mut()
                        .unwrap()
                        .insert("isDraft".into(), json!(false));
                }
            }
            Ok(pr)
        }
        "close" | "close_preflight" => {
            let issue_number_value = issue_number(payload.get("number").unwrap_or(&Value::Null))?;
            let evidence = payload.get("evidence").cloned().unwrap_or(Value::Null);
            let repository = payload
                .get("repository")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = Path::new(repository);
            if !repository.starts_with('/') && !path.is_absolute() {
                return Err(GhError::new("Choose an absolute repository path"));
            }
            if !path.is_dir() {
                return Err(GhError::new("Choose an absolute repository path"));
            }
            let commit = evidence
                .get("commit")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let commit_valid = commit.len() >= 40
                && commit.len() <= 64
                && commit.chars().all(|c| c.is_ascii_hexdigit())
                && commit
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
            let summary = evidence.get("summary").and_then(Value::as_str);
            if !commit_valid
                || summary
                    .map(|s| s.len() < 10 || s.len() > 4000)
                    .unwrap_or(true)
            {
                return Err(GhError::new(
                    "Closure requires a full commit SHA and a reviewed evidence summary",
                ));
            }
            // Validate the commit against GitHub's default branch, not a local
            // branch with an unrelated origin. A matching SHA alone is not
            // proof of a fix.
            let metadata = gh_json(runner, &["api".into(), format!("repos/{repo}")])?;
            let default_branch = metadata["default_branch"].as_str().unwrap_or_default();
            let comparison = gh_json(
                runner,
                &[
                    "api".into(),
                    format!("repos/{repo}/compare/{commit}...{default_branch}"),
                ],
            )?;
            let status = comparison["status"].as_str().unwrap_or_default();
            if status != "ahead" && status != "identical" {
                return Err(GhError::new(
                    "Evidence commit is not on the GitHub default branch",
                ));
            }
            runner.git(path, &["cat-file", "-e", &format!("{commit}^{{commit}}")])?;
            let issue = gh_json(
                runner,
                &[
                    "issue".into(),
                    "view".into(),
                    issue_number_value.clone(),
                    "--repo".into(),
                    repo.into(),
                    "--json".into(),
                    "number,state,updatedAt".into(),
                ],
            )?;
            let updated_at = payload.get("updatedAt").and_then(Value::as_str);
            if issue["state"].as_str() != Some("OPEN") || issue["updatedAt"].as_str() != updated_at
            {
                return Err(GhError::new("Issue changed; refresh its closure evidence"));
            }
            if operation == "close_preflight" {
                return Ok(
                    json!({"number": issue_number_value.parse::<i64>().unwrap_or_default(), "state": issue["state"], "commit": commit, "preflight": true}),
                );
            }
            let comment = format!(
                "AgentC2 reviewed closure evidence: https://github.com/{repo}/commit/{commit}\n\n{}",
                summary.unwrap_or_default()
            );
            runner.gh(&[
                "issue".into(),
                "close".into(),
                issue_number_value.clone(),
                "--repo".into(),
                repo.into(),
                "--comment".into(),
                comment,
            ])?;
            Ok(
                json!({"number": issue_number_value.parse::<i64>().unwrap_or_default(), "state": "CLOSED", "commit": commit}),
            )
        }
        _ => Err(GhError::new("Unsupported GitHub operation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// Synthetic gh/git runner: canned outputs keyed by the joined argv.
    struct FakeRunner {
        responses: Mutex<BTreeMap<String, Result<String, String>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new(entries: Vec<(Vec<String>, Result<String, String>)>) -> Self {
            Self {
                responses: Mutex::new(
                    entries
                        .into_iter()
                        .map(|(args, result)| (args.join(" "), result))
                        .collect(),
                ),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl GhRunner for FakeRunner {
        fn gh(&self, args: &[String]) -> Result<String, GhError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("gh {}", args.join(" ")));
            self.responses
                .lock()
                .unwrap()
                .get(&args.join(" "))
                .cloned()
                .map(|result| result.map_err(GhError::new))
                .unwrap_or_else(|| Err(GhError::new("unexpected gh call")))
        }
        fn git(&self, dir: &Path, args: &[&str]) -> Result<String, GhError> {
            let joined: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            self.calls
                .lock()
                .unwrap()
                .push(format!("git {} {}", dir.display(), joined.join(" ")));
            let key = joined.join(" ");
            self.responses
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .map(|result| result.map_err(GhError::new))
                .unwrap_or_else(|| Err(GhError::new("unexpected git call")))
        }
    }

    fn ok(text: &str) -> Result<String, String> {
        Ok(text.to_string())
    }

    #[test]
    fn repo_validation_rejects_malformed_and_dot_segments() {
        assert!(valid_repo("owner/repo"));
        assert!(valid_repo("Owner.repo/_x-1"));
        assert!(!valid_repo("owner"));
        assert!(!valid_repo("owner/repo/extra"));
        assert!(!valid_repo(".owner/repo"));
        assert!(!valid_repo("owner/.repo"));
        assert!(!valid_repo("owner r/po"));
    }

    #[test]
    fn unsupported_operations_and_bad_repos_fail() {
        let runner = FakeRunner::new(vec![]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "merge"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Unsupported GitHub operation");
        let error = github_request(
            &json!({"repo": "bad repo", "operation": "readiness"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Use a GitHub owner/repository");
    }

    #[test]
    fn readiness_checks_origin_match() {
        let runner = FakeRunner::new(vec![
            (
                vec!["remote".into(), "get-url".into(), "origin".into()],
                ok("git@github.com:owner/repo.git"),
            ),
            (vec!["api user".into()], ok(r#"{"login":"octo"}"#)),
            (
                vec!["api repos/owner/repo".into()],
                ok(r#"{"full_name":"owner/repo","default_branch":"main"}"#),
            ),
        ]);
        let result = github_request(
            &json!({"repo": "owner/repo", "operation": "readiness", "repository": "/tmp/repo"}),
            &runner,
        )
        .unwrap();
        assert_eq!(result["login"], json!("octo"));
        assert_eq!(result["defaultBranch"], json!("main"));

        let runner = FakeRunner::new(vec![(
            vec!["remote".into(), "get-url".into(), "origin".into()],
            ok("git@github.com:other/repo.git"),
        )]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "readiness", "repository": "/tmp/repo"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "Selected checkout origin must match the GitHub repository"
        );
    }

    #[test]
    fn issue_input_accepts_numbers_urls_and_filters() {
        let runner = FakeRunner::new(vec![
            (
                vec!["issue view 52 --repo owner/repo --json number,title,body,url,state,updatedAt,labels".into()],
                ok(r#"{"number":52}"#),
            ),
        ]);
        let result = github_request(
            &json!({"repo": "owner/repo", "operation": "issue", "issue": "#52"}),
            &runner,
        )
        .unwrap();
        assert_eq!(result["number"], json!(52));

        let runner = FakeRunner::new(vec![]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "issue", "issue": "https://github.com/other/repo/issues/52"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Issue URL belongs to another repository");

        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "issues", "query": "x".repeat(501)}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Invalid issue filter");
    }

    #[test]
    fn ready_rechecks_head_branch_and_state() {
        let pr = r#"{"number":7,"state":"OPEN","isDraft":true,"headRefOid":"aaaaaaaabbbbbbbbccccccccdddddddd11111111","headRefName":"task"}"#;
        let runner = FakeRunner::new(vec![
            (
                vec![format!(
                    "pr view 7 --repo owner/repo --json number,title,url,state,isDraft,headRefOid,headRefName,baseRefName,reviewDecision,statusCheckRollup"
                )],
                ok(pr),
            ),
            (vec!["pr ready 7 --repo owner/repo".into()], ok("")),
        ]);
        let result = github_request(
            &json!({"repo": "owner/repo", "operation": "ready", "number": 7, "headCommit": "aaaaaaaabbbbbbbbccccccccdddddddd11111111", "expectedBranch": "task"}),
            &runner,
        )
        .unwrap();
        assert_eq!(result["isDraft"], json!(false));

        let runner = FakeRunner::new(vec![(
            vec!["pr view 7 --repo owner/repo --json number,title,url,state,isDraft,headRefOid,headRefName,baseRefName,reviewDecision,statusCheckRollup".into()],
            ok(pr),
        )]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "ready", "number": 7, "headCommit": "0".repeat(40), "expectedBranch": "task"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "PR changed; refresh and review its current head"
        );

        let runner = FakeRunner::new(vec![]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "ready", "number": 7, "headCommit": "aaaaaaaabbbbbbbbccccccccdddddddd11111111"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "A mission branch is required to mark a PR ready"
        );
        assert!(runner.calls.lock().unwrap().is_empty());

        let runner = FakeRunner::new(vec![]);
        let error = github_request(
            &json!({"repo": "owner/repo", "operation": "ready", "number": 7, "headCommit": "A".repeat(40), "expectedBranch": "task"}),
            &runner,
        )
        .unwrap_err();
        assert_eq!(error.message, "Invalid PR head commit");
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn close_requires_evidence_and_unchanged_issue() {
        let dir = std::env::temp_dir().join("agentc2-github-close-test");
        std::fs::create_dir_all(&dir).unwrap();
        let commit = "a".repeat(40);
        let runner = FakeRunner::new(vec![
            (
                vec!["api repos/owner/repo".into()],
                ok(r#"{"default_branch":"main"}"#),
            ),
            (
                vec![format!("api repos/owner/repo/compare/{commit}...main")],
                ok(r#"{"status":"ahead"}"#),
            ),
            (vec![format!("cat-file -e {commit}^{{commit}}")], ok("")),
            (
                vec!["issue view 52 --repo owner/repo --json number,state,updatedAt".into()],
                ok(r#"{"number":52,"state":"OPEN","updatedAt":"original"}"#),
            ),
            (
                vec!["issue close 52 --repo owner/repo --comment".into()],
                ok(""),
            ),
        ]);
        // The comment argument varies, so match the prefix manually.
        let result = close_with_runner(runner, &dir, &commit);
        assert!(result.is_ok(), "{:?}", result.err());
    }

    fn close_with_runner(runner: FakeRunner, dir: &Path, commit: &str) -> Result<Value, GhError> {
        // gh issue close carries a long --comment; respond via a wrapper that
        // ignores the comment argument.
        struct CommentRunner<F: GhRunner>(F);
        impl<F: GhRunner> GhRunner for CommentRunner<F> {
            fn gh(&self, args: &[String]) -> Result<String, GhError> {
                if args.first().map(String::as_str) == Some("issue")
                    && args.get(1).map(String::as_str) == Some("close")
                {
                    return Ok(String::new());
                }
                self.0.gh(args)
            }
            fn git(&self, dir: &Path, args: &[&str]) -> Result<String, GhError> {
                self.0.git(dir, args)
            }
        }
        github_request(
            &json!({
                "repo": "owner/repo",
                "operation": "close",
                "number": 52,
                "updatedAt": "original",
                "repository": dir.display().to_string(),
                "evidence": {"commit": commit, "summary": "Reviewed evidence summary for closure."},
            }),
            &CommentRunner(runner),
        )
    }

    #[test]
    fn close_rejects_missing_or_stale_evidence() {
        let dir = std::env::temp_dir().join("agentc2-github-close-test-2");
        std::fs::create_dir_all(&dir).unwrap();
        let runner = FakeRunner::new(vec![
            (
                vec!["api repos/owner/repo".into()],
                ok(r#"{"default_branch":"main"}"#),
            ),
            (
                vec![format!(
                    "api repos/owner/repo/compare/{}...main",
                    "b".repeat(40)
                )],
                ok(r#"{"status":"behind"}"#),
            ),
        ]);
        let error = close_with_runner(runner, &dir, &"b".repeat(40)).unwrap_err();
        assert_eq!(
            error.message,
            "Evidence commit is not on the GitHub default branch"
        );

        let runner = FakeRunner::new(vec![]);
        let error = github_request(
            &json!({
                "repo": "owner/repo",
                "operation": "close",
                "number": 52,
                "repository": "/nonexistent",
                "evidence": {"commit": "a".repeat(40), "summary": "short"},
            }),
            &runner,
        )
        .unwrap_err();
        assert!(
            error.message.contains("absolute repository path")
                || error.message.contains("reviewed evidence summary")
        );
    }
}
