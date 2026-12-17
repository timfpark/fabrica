---
title: fabrica-github
description: Implementation crate providing the deterministic gh CLI wrapper, GitHub App read-only verification, and GitHub-backed routing
author: Tim Park
ms.date: 2026-12-16
ms.topic: reference
keywords:
  - rust
  - implementation
  - github
  - gh cli
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-github` encapsulates GitHub API and `gh` CLI side effects per ADRs 0002, 0003, 0004, 0006, 0019, 0020, 0021, and 0022:

* `gh`: Deterministic `gh` CLI wrapper enforcing `GH_TOKEN` identity while stripping `COPILOT_GITHUB_TOKEN` and `COPILOT_PROVIDER_*`, supporting conditional `ETag`/`If-None-Match` (`304 Not Modified`) caching for single-page reads, bounded same-host REST `Link` and GraphQL cursor pagination, batched `get_issue_states_batch` GraphQL `blockedBy` hydration with overflow pagination, `probe_work_graph_capabilities` host capability probing, `add_blocked_by`/`remove_blocked_by` helpers, adaptive jittered rate-limit backoff, and HTTP `Date` response header exposure. Uncached PR reads combine REST mergeability with GraphQL `reviewDecision` only when both APIs report the same head SHA.
  * `add_sub_issue` attaches a child by database ID and accepts duplicate attachments to the same parent. `get_parent_chain` reads up to three ancestors, nearest first, in one GraphQL query. Unsupported REST endpoints (`404`, `410`, `501`) and schemas without `Issue.parent` share one `backlog.capability_unavailable` warning per runner client and fall back to `fabrica:lineage`.
  * `list_open_pull_requests` fetches `closingIssuesReferences` in batches of up to 20 PRs per discovery pass, including after a REST `304`. Uncached detail reads include the same connection alongside `reviewDecision`. Only complete connections of at most 100 links supply deduplicated local issue numbers. Missing, failed or incomplete results emit `pr.closing_issues_unavailable` and leave Markdown fallback enabled for the affected PR.
  * `get_check_runs_info` polls Check Runs and, by default, combined Commit Statuses for the same SHA or branch. Both use bounded pagination and independent ETags. Set `checks.include_commit_statuses: false` to skip the status request. Missing advertised grants do not prevent a probe. Only an explicit Commit Status access denial for the integration or personal access token switches that repository to Check Runs alone until App token renewal or client recreation. `ci.statuses_permission_missing` warns once per client. Other `403` responses do not disable polling.
  * The shared request path retries `403` responses whose top-level JSON `message` contains `API rate limit exceeded`, `secondary rate limit`, or `abuse detection` (case-insensitive), even with positive `X-RateLimit-Remaining` and no `Retry-After`. Exhaustion returns `429` even when the caller accepts `403`.
  * `upsert_check_run` matches the authenticated App ID, gate name, and commit SHA. It reconciles persisted annotations before updating existing runs and retrying ambiguous writes, appending at most 50 diagnostics per request. Status-only updates omit annotations.
  * `create_pull_request` retries a Draft request once as Ready when GitHub rejects Draft support with HTTP `422` or explicitly requests a plan upgrade with HTTP `403`. Permission denials remain errors. REST responses supply the PR node ID and Draft state. `mark_pr_ready_for_review` and `convert_pr_to_draft` use GraphQL and distinguish changes, already-satisfied transitions, and unsupported plans or missing node IDs from API failures.
  * `request_pr_reviewers` posts the resolved human login to the PR's `requested_reviewers` endpoint. HTTP `403`, `404`, and `422` return a rejection with the status code. If a `403` signals rate limiting, both `request_pr_reviewers` and `user_has_write_permission` return a `429` error after retries are exhausted.
  * `get_pr_review_threads` loads optional line ranges, diff sides and each comment's commit OID in the existing paginated GraphQL request.
  * ADR 0021: `GhClient::get_branch_rules` and `list_repo_rulesets` paginate effective rules and summaries. `get_repo_ruleset` includes inherited policies and preserves omitted `bypass_actors` as `None`. `GhError::ruleset_forbidden` distinguishes GitHub Free private-repository plan restrictions from permission failures. Operator-only `upsert_repo_ruleset` rejects agent App clients, supports dry runs, and creates or updates only the exact repository-level `fabrica-default-branch` Ruleset using `administration: write`.
* `app`: Pure-Rust RS256 JWT signing and `rustls`-backed GitHub App installation verification, per-agent write App token minting with proactive auto-refresh (`AgentAppTokenProvider`), short-lived read-only token minting and revocation (`DELETE /installation/token`), and `GitHubReadOnlyCredentialProvider`. `AgentAppTokenProvider::capabilities` exposes the optional `checks: write` and `statuses: read` grants from the latest installation verification without another request.
  * `inspect_agent_app_installation` exposes `administration: write` warnings for `doctor` and `pool status` independently of required write-grant validation. `GhClient::get_app_id` resolves trusted App slugs for visible Ruleset bypass lists.
* `init`: Idempotent GitHub repository provisioning for `fabrica init` (ADR 0002 coordination labels and pinned central Backlog Issue). `onboarding_target` confirms operator and repository metadata; `preview_setup` shares the dry-run path and respects configured backlogs.
  * `init::onboard` reads a pinned default-branch tree, rechecks the approved plan, and uses the Git database API to create an isolated setup commit and PR or reuse matching pending work. It never force-updates a ref or merges. After merge it pairs scoped CODEOWNERS with same-SHA GitHub owner validation, checks effective policy and re-verifies after create-only Ruleset provisioning.
* `pool`: GitHub App Manifest loopback provisioning, installation verification (including policy-aware `checks: write` for agent Apps and non-fatal `statuses: read` diagnostics), and token-minting services powering `fabrica pool`.
  * `pool::onboard` resolves named selections, verifies each selected App and the shared read-only App against the target and plans only missing registrations or installations. Installation changes stay in the operator's browser. A completed plan returns only the verified selection for preflight, excluding unrelated Apps and telemetry credentials.
  * `pool::registration` stages each completed manifest conversion in a private recovery file. Onboarding and provisioning lock the pool directory only while merging into the latest metadata, never replace an existing key and block the affected identity on [unresolved recovery](../../docs/cli.md#fabrica-onboard).
* `routing`: GitHub-backed human-owner resolution combining issue author, `needs-triage` timeline unlabel events, and Backlog Issue creator queries.
* `prerequisites`: Read-only, per-poll-cycle memoized live GitHub prerequisite evaluator across `merged`, `table`, and `native` dependency sources (ADR 0004 & ADR 0019), enforcing strict `CLOSED (COMPLETED | null)` satisfaction, fail-closed cross-repo redaction guards, and unified hybrid three-color DFS cycle detection.
* `backlog_lock`: Atomic `refs/fabrica/locks/backlog` Git-ref lease client with fresh orphan commits, `422` contention equal-jitter backoff, server-clock stale takeover, pre-write ownership/TTL fencing, and safe SHA-checked release.
* `backlog`: Locked Backlog Issue mutation coordinator implementing surgical patching, pre-lock `merged`-mode `blockedBy` prefetch and `native`-mode row-only completion, semantic post-write verification, bounded concurrent human UI conflict reconciliation, stage-specific fallbacks, and dry-run-by-default `sync_backlog_dependencies` native `blocked_by` backfill.
  * ADR 0011 grooming and decomposition share the backlog lease. Each decomposition attempt writes children and downstream rewrites in one request. A superseding edit aborts the retry; exhausted verification posts the child issue numbers on the parent.
* `timeline`: Read-only `HttpGitHubTimelineClient` implementing `fabrica-core::telemetry_api::GitHubTimelineClient` with per-repo read-only GitHub App installation token caching (or validated fine-grained read-only token), bounded same-origin RFC 8288 `Link` pagination with loop/cap protection, and partial single-page conditional `ETag`/`If-None-Match` polling.
  * Cross-referenced PRs share the batched `closingIssuesReferences` reader. Each distinct local PR is queried once per timeline fetch. Complete results, including empty lists, replace Markdown closing keywords during linkage and trace verification. Unavailable results allow Markdown fallback and suppress the timeline `ETag` so the next poll retries.
* `agent_adapter`: Concrete `GitHubAgentPort` and `BacklogPort` implementations bridging `GhClient`, `PrerequisiteResolver`, and `BacklogCoordinator` to `fabrica-core` contracts.
  * `comment_issue_with_id` returns the positive numeric `id` from the issue or PR conversation comment POST. Missing or malformed metadata after a successful write returns `None` without a retry or lookup. Write failures still propagate.
