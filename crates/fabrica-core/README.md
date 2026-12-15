---
title: fabrica-core
description: Pure, I/O-free Contract crate owning Fabrica configuration, domain types, secret redaction, routing, and diagnostic calculations
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - rust
  - contract
  - fabrica-core
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Contract (library only)
* **Workspace dependencies:** None

`fabrica-core` owns Fabrica's pure, synchronous, I/O-free domain types and calculations shared across runner adapters and telemetry services:

* `config`: `.fabrica/config.yml` (`version: 1`) schema (including ADR 0016 `agents.trusted_logins` pool allowlist, per-stage `models`, `reasoning_effort`, `context_tier`, and ADR 0019 `backlog` backend/dependency-source/`project_v2`/`issue_types` settings), strict precedence merging (`CLI > env > YAML > defaults`), validation, `runner.min_version` checking, and cross-model diversity checks.
* `stage`: Exhaustive seven-stage lifecycle enum (`readiness` through `followup`) and workspace mode metadata.
* `prompt`: Embedded seven-stage Markdown templates, single-pass `{{variable_name}}` interpolation, `<untrusted_*>` XML framing, deterministic UTF-8 byte budgets, `origin/main` override assembly, Stage 4 `scoped_guides`, and repair-pass prompt generation.
* `output`: Sentinel and narrow trailing fenced-JSON extraction plus versioned (`schema_version: 1`) per-stage schema and semantic invariant validation.
* `agent`: Issue Agent lifecycle DTOs, Stage 1 Tier 1/Tier 3 eligibility and CONWIP rules, assignment-timeline sole-ownership verification, ADR decision-summary filtering, structured GitHub comment and runner-verified PR body formatters (including `clean_pr_title`, `clean_pr_summary_bullets`, and `refresh_pr_body_summary`), and outbound port traits (`GitHubAgentPort`, `BacklogPort`, `GitWorkspacePort`, `StageRunnerPort`, `LocalCheckRunnerPort`, `AgentRuntimePort`).
* `markdown`: Shared CommonMark §4.5 fenced code block opening and closing fence detection (`MarkdownFence`, `detect_opening_fence`, `is_closing_fence`) reused by `agent`, `attempt`, `backlog`, and `marker`.
* `marker`: ADR 0016 unified GitHub HTML comment marker stripping/parsing pipeline (`strip_non_executable_markdown`, `extract_markers`, `extract_verified_markers`, `MarkerVerificationContext`, `IdempotencyTarget`), Form A/B formatters (`format_kv_marker`, `format_delimiter_marker`), closed `TrustTier`/`MarkerSurface`/`MarkerRejectionReason` enums and `marker.rejected` telemetry DTOs, pure Tier 1 (`is_trusted_runner`) and Tier 2 (`is_authorized_human`) `TrustedActorPolicy` evaluation, per-kind required-field/role/entity-scope verification, canonical `fabrica:trace` cryptographic verification (`verify_trace_anchor`), and Tier 3 `fabrica:backlog` delimiter pairing verification (`verify_backlog_delimiters`).
* `convergence`: Pure Stage 1 Tier 1/Tier 2 PR selection, claim-timeout, and blocking `[bot]` `CHANGES_REQUESTED` re-review routing / offline-blocker wait-timestamp rules (`active_bot_changes_requested_reviews`, `evaluate_peer_review_routing`, `evaluate_post_approval_needs_review`, `offline_blocking_bot_review_wait_since`), unified diff commentable-line parsing and `commit_id`-pinned review submission building with out-of-diff/`422` `## Findings` folding, distinct peer approval, active `CHANGES_REQUESTED` review selection and already-addressed detection (`are_changes_requested_already_addressed`), Stage 5a feedback thread and review-body entry synthesis (`build_stage5a_feedback_entries`), Stage 4/7 review-body and feedback-summary context builders (`build_review_body_entries`, `build_stage4_review_context_entries`, `build_stage7_followup_review_entries`), and round counting, CI check summarization and deterministic failure attribution (`pr_regression`, `inherited_from_main`, `infra_flake`, `unknown`), and Stage 4/5 comment formatters.
* `completion`: Stage 6 human reserved-path and `require-human-merge` gate evaluation (`HumanMergeGateDecision`), merge-readiness handoff formatting, and Stage 7 follow-up issue formatting.
* `attempt`: Canonical single-line `fabrica:attempt` PR marker and `fabrica:trace` anchor parser/writer with code-fence stripping, author filtering, SHA deduplication, and `needs-human` reset windowing.
* `backlog`: ADR 0004 & ADR 0019 backend-agnostic backlog target contracts (`BacklogTarget`, `ProjectOwner`, `DependencySource`, `PrerequisiteRef`), Backlog Issue Markdown table parser (fence/comment/marker handling, escaped pipes, CRLF/LF, malformed/duplicate row classification, CONWIP counter), prerequisite parser, unified three-color DFS cycle detector over merged `(table_edges, native_edges)`, surgical line/cell row patcher with pre-write invariant self-check, and semantic post-write verification/precondition evaluators.
* `backlog_lock`: Canonical `refs/fabrica/locks/backlog` commit metadata parser/formatter, TTL clamping, server-clock expiry + grace math, pre-write ownership/TTL fencing, equal-jitter backoff, and stale-delete jitter calculations.
* `telemetry`: Deterministic `issue_trace_id`, W3C `TRACEPARENT` and `OTEL_RESOURCE_ATTRIBUTES` builders, command classification and fingerprinting, `--usage-output-file` parsing, canonical NDJSON log records, and telemetry/metrics port traits.
* `telemetry_api`: ADR 0007 telemetry ingestion/query DTOs, `TelemetryStore` (with test-wrapper forwarding macro `delegate_telemetry_store!`) and `GitHubTimelineClient` outbound port traits, live fleet liveness, canonical `agent_fleet_state` projection (`project_fleet_event`, `project_fleet_events`, `project_fleet_states`, `sort_fleet_events`, `RUN_TAKEOVER_GRACE_SECONDS`, and placeholder defaults), canonical `execution_baselines` projection and source filtering (`project_execution_baseline`, `BaselineSourceFilter`, `compute_host_profile_hash`, ADR 0010 `source == "test_validity"` exclusion, and `source == "tier2_review_claim"` exclusion), and SSE stream envelopes.
* `topology`: ADR 0017 read-side workflow topology descriptor contracts (`TopologyDescriptor`, node/edge/loop descriptors), deterministic built-in workflow catalog (`feature_delivery` and `security_review`), shared loop/sort/projection value types (`SpanPassKind`, `IssueLoopSummary`, `IssuesSortMode`, `WorkflowStageExecutionRecord`, `WorkflowTransitionItem`, `WorkflowLoopCycleItem`, `UnitTopologyProjection`), and pure deterministic workflow-unit loop/transition attribution (`WorkflowUnitAttributionInput`, `attribute_workflow_unit`, also driving extended `decompose_issue_timeline`), re-exported from `telemetry_api`.
* `copilot`: Deterministic `copilot` CLI flag and scrubbed child-environment builders, JSONL stream and tool-thrashing tracker, seven exit classifications, cumulative credit budget, and outbound port traits.
* `pool`: ADR 0006 Spanish A–Z agent roster, GitHub App manifest builders, `pool.json` schema, and `fabrica pool` env/dry-run formatting (including ADR 0016 `FABRICA_TRUSTED_AGENT_LOGINS` emission).
* `secret`: `SecretString` (redacted `Debug`, zeroized on drop) and `SecretRedactor`.
* `routing`: Deterministic ADR 0002 human-owner fallback resolver.
* `diagnostics`: Tool version parsing, `copilot --help` capability probing (including optional `--sandbox`, `--reasoning-effort`, and `--context` flags when configured), `settings.json` sandbox checks, read-only token/App permission validation, and Backlog Issue discovery rules.
* `governance`: ADR 0021 pure, I/O-free `.github/CODEOWNERS` parity engine: `CodeownersFile` parser (comments, inline comments, escaped spaces, empty-owner un-owning resets, and `[bot]`/malformed/unsupported-syntax/catch-all anomaly linting), deterministic `globset`-to-`CODEOWNERS` translator, `# fabrica:codeowners:start`/`end` managed-block renderer and byte-preserving sync writer, decidable-subset DFA structural coverage verifier (`UncoveredByOverride`, fail-closed `IndeterminateCoverage`, self-protection, and shadowed-file detection), and tracked-file corroboration helper.
* `init`: ADR 0002 coordination label specs, Backlog Issue starter body, `fabrica init` report formatting, and embedded downstream starter repository templates loaded from `templates/` (`config.yml` and `issue-templates/`).
* `http`: `gh api --include` response parsing (`ETag`, `Date`, `X-RateLimit-*`, `Retry-After`), RFC 8288 `Link` pagination parsing and same-origin/base-path validation, `per_page` extraction, and adaptive jittered backoff math.
* `worktree`: Canonical `issue/<n>-<slug>` branch naming and ADR 0003 untrusted-folder path validation.
