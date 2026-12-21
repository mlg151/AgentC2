#!/usr/bin/env bash
set -euo pipefail
# Both the builder and the packaged companion use this same disposable fixture.
test "$GITHUB_ACTIONS" = true
test "$RUNNER_ENVIRONMENT" = github-hosted
test "$(getent passwd agentc2-qa | cut -d: -f6)" = /home/agentc2-qa
test "$(id -gn agentc2-qa)" = agentc2-qa
test "$(getent passwd agentc2-package-qa | cut -d: -f6)" = /home/agentc2-package-qa
test -s "$RUNNER_TEMP/agentc2-ci-known-hosts"
helper=/usr/local/bin/agentc2-host
test "$(realpath -m "$helper")" = "$helper"
test ! -e "$helper"
test ! -L "$helper"
sudo groupadd agentc2-worktree-ci
sudo usermod -aG agentc2-worktree-ci agentc2-qa
sudo usermod -aG agentc2-worktree-ci agentc2-package-qa
sudo install -o root -g agentc2-worktree-ci -m 0750 target/debug/agentc2-host "$helper"
