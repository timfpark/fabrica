---
title: fabrica-github
description: Implementation crate providing the deterministic gh CLI wrapper, GitHub App read-only verification, and GitHub-backed routing
author: Tim Park
ms.date: 2026-12-12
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

`fabrica-github` encapsulates GitHub API and `gh` CLI side effects per ADRs 0002, 0003, 0004, and 0006:

* `gh`: Deterministic `gh` CLI wrapper enforcing `GH_TOKEN` identity while stripping `COPILOT_GITHUB_TOKEN` and `COPILOT_PROVIDER_*`, supporting conditional `ETag`/`If-None-Match` (`304 Not Modified`) caching for single-page reads, bounded same-host REST `Link` and GraphQL cursor pagination, adaptive jittered rate-limit backoff, and HTTP `Date` response header exposure.
* `app`: Pure-Rust RS256 JWT signing and `rustls`-backed GitHub App installation verification, per-agent write App token minting with proactive auto-refresh (`AgentAppTokenProvider`), short-lived read-only token minting and revocation (`DELETE /installation/token`), and `GitHubReadOnlyCredentialProvider`.
* `init`: Idempotent GitHub repository provisioning for `fabrica init` (ADR 0002 coordination labels and pinned central Backlog Issue).
* `pool`: GitHub App Manifest loopback provisioning, installation verification, and token-minting services powering `fabrica pool`.
* `routing`: GitHub-backed human-owner resolution combining issue author, `needs-triage` timeline unlabel events, and Backlog Issue creator queries.
* `prerequisites`: Read-only, per-poll-cycle memoized live GitHub prerequisite evaluator mapping `COMPLETED`/`null`, `OPEN`, `NOT_PLANNED`, `DUPLICATE`, `404`/`410`, and pull requests alongside three-color DFS cycle anomalies.
* `backlog_lock`: Atomic `refs/fabrica/locks/backlog` Git-ref lease client with fresh orphan commits, `422` contention equal-jitter backoff, server-clock stale takeover, pre-write ownership/TTL fencing, and safe SHA-checked release.
* `backlog`: Locked Backlog Issue mutation coordinator implementing surgical patching, semantic post-write verification, bounded concurrent human UI conflict reconciliation, and stage-specific fallbacks.
* `timeline`: Read-only `HttpGitHubTimelineClient` implementing `fabrica-core::telemetry_api::GitHubTimelineClient` with per-repo read-only GitHub App installation token caching (or validated fine-grained read-only token), bounded same-origin RFC 8288 `Link` pagination with loop/cap protection, and partial single-page conditional `ETag`/`If-None-Match` polling.
* `agent_adapter`: Concrete `GitHubAgentPort` and `BacklogPort` implementations bridging `GhClient`, `PrerequisiteResolver`, and `BacklogCoordinator` to `fabrica-core` contracts.
