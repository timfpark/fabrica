---
title: Architecture Decision Records
description: Index of architectural decisions
author: Tim Park
ms.date: 2026-12-09
ms.topic: reference
keywords:
  - adr
  - architecture
estimated_reading_time: 2
---

## Purpose

Architecture decision records capture consequential technical choices, the
alternatives weighed against them, and the trade-offs accepted. An ADR explains
why the application is built the way it is, so a later reader can tell a
deliberate decision from an accident.

Decisions that have not been made yet carry a story in the Github Backlog
alongside the delivery work they unblock.

Every subsystem shares this log and its numbering, including decisions that
affect only one subsystem. ADR and backlog numbers are independent. Each record
starts with a `Decision summary` so contributors and coding agents can read the
active rules without paging through rejected options, and lists the subsystems
it governs in its `subsystems` frontmatter repeated in the `Subsystems` column below.
When a new ADR amends one or more earlier ADRs, record the amendment
bidirectionally: list `amends [ADR NNNN](./NNNN-slug.md)` on the new ADR's
`Status` line and add `amended YYYY-MM-DD by [ADR NNNN](./NNNN-slug.md)` to
each amended ADR's `Status` line.

## Records

| ADR                                                                            | Title                                                                                                 | Subsystems                                    | Summary                                                                                                                                                                     | Status   |
|--------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------|-----------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------|----------|
| [0001](./0001-monorepo-structure.md)                                           | Monorepo Structure and Software Factory Foundations                                                   | `repo`, `backlog`, `devcontainer`             | Establishes minimal monorepo layout, locked central GitHub Issue backlog, per-role `gh` CLI auth, and lean devcontainer.                                                    | Accepted |
| [0002](./0002-issue-agent-lifecycle.md)                                        | Issue Agent Core Lifecycle                                                                            | `agent`, `backlog`, `config`                  | Defines the seven-stage Issue Agent state machine, three-tier work selection, peer-pool code review, `.fabrica/config.yml`, and locked backlog edits.                       | Accepted |
| [0003](./0003-stage-prompts-contracts-observability.md)                        | Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability                            | `agent`                                       | Specifies stage prompt templates and overrides, non-interactive `copilot` CLI invocation, per-stage JSON contracts, PR attempt markers, and NDJSON logging.                 | Accepted |
| [0004](./0004-backlog-schema-parser-and-lock-protocol.md)                      | Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol                                    | `backlog`, `agent`                            | Specifies the Backlog Issue table schema, tolerant parser and surgical patch invariants, prerequisite resolution, Git-ref lock edge cases, and UI conflict retry.           | Accepted |
| [0005](./0005-outer-runner-runtime-packaging-and-adoption.md)                  | Outer Runner Runtime, Packaging, and Downstream Repository Adoption                                   | `repo`, `agent`, `devcontainer`               | Selects Rust (unified Cargo workspace), dual static CLI and OCI container packaging, monorepo crate layout, devcontainer + `sccache` setup, and pool topology.              | Accepted |
| [0006](./0006-github-app-agent-identities.md)                                  | GitHub App Agent Pool Identities, Bot-Safe Claiming, and Provisioning                                 | `agent`, `backlog`, `config`, `tools`         | Defines per-agent GitHub App auth with auto-refreshing tokens, bot-safe Stage 1/Stage 4 claiming, and Spanish A–Z pool provisioning via `fabrica pool`.                     | Accepted |
| [0007](./0007-telemetry-database-state-ledger-and-outbox.md)                   | Software Factory Telemetry Database, Central State Ledger, and Outbox                                 | `agent`, `backlog`, `observability`           | Defines phased Rust telemetry API, SQLite/PostgreSQL storage, live agent heartbeats, timeline reconciliation, query/SSE API, and optional ledger/outbox.                    | Accepted |
| [0008](./0008-observability-web-ui-and-dashboard.md)                           | Observability Web UI, Live Agent Fleet View, and Dashboard Deployment                                 | `observability`, `deploy`, `repo`             | Defines five read-only multi-repo/agent dashboard views, SSE/polling, strict CSP/XSS and auth posture, and telemetry deployment (stack settled in ADR 0009).                | Accepted |
| [0009](./0009-webapp-implementation-architecture.md)                           | Webapp Implementation Architecture, Frontend Toolchain, and API Client                                | `observability`, `deploy`, `repo`             | Selects React 19/TypeScript 6/Vite 8 SPA, OpenAPI 3.1 + `openapi-fetch`, `rust-embed` asset serving, CSS Modules + SVG charts, and Oxlint/Vitest/Prettier gates.            | Accepted |
| [0010](./0010-deterministic-test-validity-and-suite-integrity.md)              | Deterministic Test-Validity and Test-Suite Integrity Verification                                     | `agent`, `config`, `observability`            | Defines per-change-class test invariants, isolated base-plus-tests worktrees, non-vacuity checks, anti-weakening gates, and telemetry baseline isolation.                   | Accepted |
| [0011](./0011-automated-issue-decomposition.md)                                | Automated Issue Decomposition and Backlog Split Protocol                                              | `agent`, `backlog`, `config`, `observability` | Defines trigger-agnostic single-issue decomposition, cross-model split critique, human approval/decline markers, and shared ADR 0004 Backlog mutation primitives.           | Accepted |
| [0012](./0012-rust-workspace-crate-architecture-and-testing.md)                | Rust Workspace Four-Kind Crate Architecture, Dependency Matrix, and Composition-Root Testing          | `repo`, `agent`, `observability`              | Codifies the four-kind crate matrix (`Kit`/`Contract`/`Implementation`/`Binary`), 11-crate map, port-trait wiring, conformance tests, and workspace lint posture.           | Accepted |
| [0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)   | Runner Process Lifecycle, Singleton Instance Locking, Exit-Code Contract, and Self-Update Supervision | `agent`, `config`, `tools`                    | Codifies same-host and cross-host `(repo, agent)` singleton locks, exit codes `0`/`1`/`75`/`78`, phase-boundary self-updating, and credential-safe `fabrica-git`.           | Accepted |
| [0014](./0014-pluggable-verification-gates-and-multimodal-ui-review.md)        | CI Visual Capture and Read-Only Multimodal UI Review                                                  | `agent`, `config`                             | Defines CI-only SHA-pinned visual capture, artifact/anti-weakening validation, and read-only Stage 4 `visual_review` while deferring `checks.gates[]`.                      | Accepted |
| [0015](./0015-periodic-security-review-workflow-topology.md)                   | Periodic Security Review Workflow Topology                                                            | `agent`, `config`, `observability`, `backlog` | Defines the N=2 `security_review` workflow: triggers, single-flight lock, watermarks, read-only scan + cross-model verify, fail-closed disclosure, and telemetry.           | Accepted |
| [0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)     | GitHub HTML Comment Marker Protocol and Trust-Boundary Security Model                                 | `agent`, `backlog`, `config`, `observability` | Unifies `<!-- fabrica:* -->` grammar, Markdown-stripping parsing, `fabrica:trace`, three-tier actor/scope trust verification, and `marker.rejected` telemetry.              | Accepted |
| [0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) | Workflow Topology Observability, Loop Attribution, and Longitudinal Issue Progression Views           | `observability`, `agent`, `repo`              | Defines read-side topology descriptors, backward/intra-phase loop attribution, SQLite/PostgreSQL projections, `/v1/topologies*`, Topology View, and longitudinal `/issues`. | Accepted |
| [0018](./0018-factory-metrics-view-and-backlog-retirement.md)                  | Retire /backlog View and Reimagine /kpis as Factory Metrics                                           | `observability`, `agent`, `repo`              | Retires `/backlog` into a redirect, reimagines `/kpis` as three-band Factory Metrics, and adds CONWIP cap telemetry, `/v1/kpis/throughput`, and additive Rework breakdown.  | Accepted |
| [0019](./0019-native-github-work-graph-and-backlog-backends.md)                | Native GitHub Work-Graph Primitives and Optional Projects v2 Backlog Backend                          | `backlog`, `agent`, `config`                  | Adopts native Sub-issues (dual-written with `fabrica:lineage`) and `blocked_by` (`merged` default), defers org-only Issue Types, and adds optional Projects v2 backend.     | Accepted |
| [0020](./0020-native-github-checks-api-and-unified-ci-gating.md)               | Native GitHub Checks API, Interactive Check Run Actions, and Unified CI Status Gating                 | `agent`, `config`, `tools`                    | Adopts native `fabrica/*` Check Runs (`auto` default), bounded annotations, ADR 0016 parity, deferred webhook actions, and ETag-cached Check Run + Commit Status CI gating. | Accepted |
| [0021](./0021-server-enforced-governance-rulesets-and-scoped-codeowners.md)    | Server-Enforced Governance via Repository Rulesets and Scoped CODEOWNERS Parity                       | `repo`, `agent`, `config`, `tools`            | Defines scoped CODEOWNERS parity, ~DEFAULT_BRANCH Ruleset recipe, GitHub plan/tier audit matrix, refs/fabrica/locks/* compatibility, and mandatory doctor enforcement.      | Accepted |
| [0022](./0022-native-pull-request-ergonomics.md)                               | Native Pull Request Ergonomics (Draft PR Lifecycle, Human Review Requests, and Suggestion Blocks)     | `agent`, `config`                             | Adopts author-owned Draft PR transitions (keeping `needs-review` authoritative), best-effort human `requested_reviewers`, and validated Stage 4/5a `suggestion` blocks.     | Accepted |
| [0023](./0023-github-app-webhooks.md)                                          | GitHub App Webhooks for Runner Wakeups and Timeline Reconciliation                                    | `agent`, `observability`, `config`, `deploy`  | Defines signed delivery from the shared read-only App, durable deduplication, advisory SSE wakeups, direct timeline updates and conditional REST backfill.                  | Accepted |
