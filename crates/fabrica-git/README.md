---
title: fabrica-git
description: Implementation crate providing Git worktree lifecycle management and origin/main read utilities
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - rust
  - implementation
  - git
  - worktrees
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-git` encapsulates local Git repository and worktree side effects per ADRs 0002, 0003, and 0005:

* Clean `origin/main` refresh and `git show origin/main:<path>` reads for tamper-resistant config, `.fabrica/prompts/` overrides, and Stage 4 `scoped_guides` loading (`origin_main`).
* `worktree::resolve_onboarding_origin` requires one matching GitHub.com fetch and push destination without disclosing raw remote URLs.
* `GitWorkspacePort::uses_push_token_for` checks the effective origin push URL and HTTP header overrides before relying on the publisher's HTTPS token for a workflow edit.
* `preview`: Read-only worktree guides and ADRs for `render-prompt --fixture` and `render-prompt --source worktree`. Only the latter loads local prompt overrides and appends. Shares ancestor guide discovery with `origin_main` but does not implement the production `OriginMainReader` port.
* Post-exit Git worktree invariant verification (`GitWorktreeVerifier`) enforcing read-only cleanliness/HEAD checks and mutating commit/merge post-conditions. The existing porcelain status read supplies a bounded, redacted summary with both status columns intact.
* `GitWorkspacePort::is_working_tree_clean` checks porcelain status for staged, unstaged and untracked changes, propagating Git errors.
* `GitWorkspacePort::remote_branch_sha` uses authenticated `git ls-remote` to check the exact `refs/heads/<branch>` on origin without fetching or changing refs. It ignores stale local tracking refs and reports lookup errors separately from missing branches.
* `GitWorkspacePort::delete_remote_branch` deletes a verified feature head without a checkout. It checks the runner lease and a single matching fetch and push destination, then uses an explicit `--force-with-lease` so an intervening push prevents deletion.
* `GitWorkspacePort::stage5c_target` fetches the target repository's default tip and checks ancestry against the PR SHA without a checkout. Local sync merges and verifies that pinned tip, even if the tracking ref advances. Only unmerged paths with combined text hunks qualify for automated conflict resolution.
* `GitWorkspacePort::commit_tracked_paths` commits just the named tracked files for Stage 5a, using literal Git pathspecs and leaving publication to the runner.
* Detached read-only worktrees at `origin/main` (Stages 2 and 7) and exact PR `headRefOid` (Stage 4).
* `GitWorkspacePort::verification_base` resolves the unique merge base against the configured default branch. `verification_checkout` leases disposable detached trees and can restore a single committed test path without touching the feature checkout.
* `GitWorkspaceAdapter` implements [ADR 0015](../../docs/adrs/0015-periodic-security-review-workflow-topology.md) `SecurityReviewWorkspace`. It pins the target repository's default tip, measures cumulative first-parent diffs oldest first against `security_diff_bytes`, excludes lockfile payloads and flags a truncated first commit. The detached lease verifies cleanliness and HEAD at the selected chunk, not a later tip.
  * First runs and unreachable stored bases select one subsystem at the tip. Hybrid runs rotate only when caught up. Discovery sorts tracked top-level directories, expanding `crates/` and using `.` for a flat repository. Full sweeps return all configured or discovered entries. Planning never writes the watermark.
* `compute_pr_diff` pins a unique merge base for the full head SHA. It reads all paths separately from the prompt diff with NUL separators and rename detection disabled so both rename endpoints reach the human gate. Missing or ambiguous bases and undecodable paths fail the read.
* `recover_pr_diff` uses the verified delivery target and PR head SHAs, fetching missing objects from the PR ref or by SHA. The same merge-base diff and path reads work after branch deletion, independently of the post-merge Stage 7 checkout.
* Feature worktree creation (`issue/<n>-<slug>`) recording exact `base_sha`, plus remote PR branch reconstruction after runner restarts. Canonical remote branch names (`WorktreeGuard::branch()`) are separated from collision-free ephemeral local Git branches (`<branch>--fabrica-<8-hex-id>`, exposed via `WorktreeGuard::local_branch()`), so agents sharing a local `.git` repository with human checkouts or unmanaged local `refs/heads/<branch>` refs never collide with or delete them while pushing `HEAD:refs/heads/<branch>` cleanly.
* Per-agent worktree namespacing under `<workdir>/<sanitized-agent-login>/`, untracked owner/PID metadata tracking (`WorktreeHolder` and `WorktreeOwnerMetadata`, persisting both canonical `branch` and ephemeral `local_branch`), shared-clone advisory locking (`<git-common-dir>/fabrica-worktrees.lock`) serializing canonical-branch conflict resolution through owner-metadata publication across sibling runners, and fail-safe reaping of stale dead-PID and same-PID-different-`run_id` Fabrica worktrees while preserving live sibling-agent worktrees, unmanaged human worktrees/branches, and any existing directory not positively confirmed as a registered linked worktree of the clone whose `<git-dir>/fabrica-holder` runner identity and checkout state match its recorded ownership metadata.
* Placement validation outside the main repository root and trusted parent directories, with RAII `WorktreeGuard` forced cleanup.
* Credential-safe remote fetching (`refresh_origin_main_with_token`, `fetch_pr_commit_with_token`, `WorktreeManager::with_token_provider`) and branch pushing (`push_branch_with_token`) via ephemeral `GIT_ASKPASS`, plus concrete `GitWorkspacePort` / `WorktreeLease` adapters (`agent_adapter`).
  * Git subprocesses and their hooks do not inherit the runner's [wakeup read token](../../docs/cli.md#idle-discovery-wakeups).
* `GitWorkspaceAdapter::with_lease_fence` rejects branch pushes after runner lease loss, even if Git credentials were resolved earlier.
