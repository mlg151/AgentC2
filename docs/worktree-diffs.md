# Live worktree diffs

Select an owned worktree unit and press **Alt+D** or click **Diff** in its pane. The drawer lists changed files on that unit's SSH host, including staged, unstaged, and untracked paths. It shows staged and unstaged text hunks separately. `j`/`k` move through files while the drawer has focus; click a hunk to select it, then `s` stages that hunk and `r` opens an inline revert confirmation. Closing the drawer returns focus to the terminal. The drawer polls only while visible, retries failed reads with 6–30 second backoff, and labels its last contents stale when the host is unavailable.

![An owned worktree unit with two unstaged hunks in the diff drawer](screenshots/worktree-diff.png)

At narrower widths, the drawer overlays its pane so the terminal and changed-file list remain accessible: [narrow-window screenshot](screenshots/worktree-diff-narrow.png).

Git runs on the remote host through the existing host-key-verified helper. Requests include both the managed tmux session and its worktree operation ID; the helper checks the private ownership record, current Git worktree path/branch, and tmux metadata before reading or changing files. A changed path is sent to the renderer with an opaque ID, so spaces, newlines, and Unicode do not become shell arguments. External diff helpers and text conversion are disabled. A read is limited to 100 changed files and 512 KB per file; binary changes, oversized diffs, untracked files, and file-level mode changes are labeled without hunk actions.

Hunk mutations also require the desktop to hold the session’s existing input ownership; paired observers cannot modify an owned worktree through this drawer. The renderer never supplies patch text for a mutation. Stage, unstage, and revert send the selected hunk ID and snapshot revision; the remote helper regenerates the patch, rejects stale revisions, checks whether Git can apply it, and applies only that hunk. Stage and unstage change the index only; revert acts on the working file only after the inline confirmation. If an agent changes a reviewed hunk before the operation, Git's context check rejects the patch; changes outside that hunk are preserved. The drawer then refreshes so the user can review the current state. For untracked, binary, and mode-only changes, use Git directly in the worktree.

`tests/worktree-diff.py` checks partial staging, single-hunk revert, stale snapshots, unusual names, staged renames, binary files, large output, and wrong-unit rejection with disposable repositories. The live workspace regression checks the renderer, SSH helper, staged/index result, revert, dirty archive refusal, and cleanup against a fixture tmux unit.

The same drawer reviews and publishes a branch without a second workflow. **Generate message** creates an editable message from the reviewed paths; **Commit** commits only the staged index, **Push branch** pushes the owned branch to `origin`, and **Open PR** uses the existing host `gh` helper with the optional base branch (GitHub’s default when blank). Each commit, push, and PR mutation requires a full reviewed `headCommit` and the same managed name/operation identity; arbitrary GitHub `pr_create` callers are rejected. The remote helper checks the local HEAD and requires normalized fetch/push origins to identify the same repository before mutation, then verifies the exact `origin/<branch>` ref with `git ls-remote`: push verifies it after publication, and PR creation verifies it before and after creation plus the created PR's actual `headRefOid`. A timeout or concurrent ref change is surfaced without automatically replaying the command; inspect Git/GitHub before retrying.

The created PR is saved on the existing worktree ownership record and appears as a compact PR link and CI badge in the session header. The companion header refreshes CI through the existing GitHub PR read operation; the native header renders the saved PR/CI status from that record. Untracked, binary, oversized, and file-level mode changes still require Git directly; no new worker protocol, journal format, or storage subsystem is introduced.

![Unified review, commit, push, and PR drawer](screenshots/worktree-review.png)

![Compact PR link and CI badge in the worktree session header](screenshots/worktree-review-header.png)

![Narrow diff drawer layout](screenshots/worktree-review-narrow.png)

![Compact PR and CI badge at the narrow desktop layout](screenshots/worktree-review-narrow-header.png)

`crates/host/tests/worktree_diff.rs` covers commit/push against disposable Git repositories, while `crates/core/src/github.rs` tests PR creation with mocked Git and GitHub boundaries, including missing/stale HEADs and origin validation. `tests/worktree-review.e2e.cjs` exercises the production drawer and session header with mocked IPC, verifies the reviewed SHA is sent, checks the narrow layout, and captures the screenshots. No authenticated remote push or PR creation is used by these tests.
