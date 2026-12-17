---
title: "ADR 0019: Native GitHub Work-Graph Primitives and Optional Projects v2 Backlog Backend"
description: Defines adoption of native GitHub Sub-issues and Issue Dependencies (blocked_by), deferral of organization-only Issue Types as a control plane, an optional Projects v2 BacklogPort backend, personal vs. organization capability parity, and incremental migration from the Markdown Backlog Issue
author: Tim Park
ms.date: 2026-12-14
ms.topic: concept
subsystems:
  - backlog
  - agent
  - config
keywords:
  - adr
  - backlog
  - sub-issues
  - blocked_by
  - issue dependencies
  - issue types
  - projects v2
  - work graph
  - backlog port
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-14); amends [ADR 0001](./0001-monorepo-structure.md) (retains the central Markdown Backlog Issue as the zero-config default while adopting native Sub-issues and `blocked_by` Issue Dependencies and authorizing optional organization-level Projects v2 as a `BacklogPort` backend), [ADR 0002](./0002-issue-agent-lifecycle.md) (extends `.fabrica/config.yml` `backlog` configuration with `backend`, `dependency_source`, `project_v2`, and `issue_types`, and evaluates native `blocked_by` dependencies in Stage 1 Tier 3), [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (extends `PrerequisiteResolver` with `backlog.dependency_source` (`merged` | `table` | `native`), cross-repo fail-closed `blocked_by` evaluation, hybrid cycle detection, Stage 6 unblocking refinement under native dependencies, and backend-agnostic `BacklogPort` contracts), [ADR 0006](./0006-github-app-agent-identities.md) (adds optional `organization_projects: write` GitHub App permission when `backlog.backend: project_v2` is enabled on organization repositories while keeping baseline manifests unchanged), and [ADR 0011](./0011-automated-issue-decomposition.md) (dual-writes native GitHub Sub-issues and `blocked_by` edges in `materialize_decomposition`, computes `max_depth` across both `fabrica:lineage` and native `parent` chains, and defines native Sub-issues semantics for `replace_with_children` and `rescope_parent`); amended 2026-12-15 to align fatal backlog configuration and capability failures in `fabrica run` preflight and `fabrica doctor` with [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (exit `1`).
* Subsystems: `backlog`, `agent`, `config`
* **Disposition matrix across native GitHub work-graph primitives:**
  * **Sub-issues API — Adopt (dual-write alongside `fabrica:lineage`):** Available on both personal (`User`) and organization (`Organization`) repositories using existing `issues: write` / `issues: read` scopes. `materialize_decomposition` (`#170`) attaches created child issues via `POST /repos/{owner}/{repo}/issues/{parent}/sub_issues` while retaining `<!-- fabrica:lineage ... -->` markers for [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) idempotency trust verification, O(1) root/depth inspection, and GHES graceful fallback (`decomposition.native_sub_issues: true`). Effective depth enforces `max(lineage_marker_depth, native_parent_chain_depth)`.
  * **Issue Dependencies (`blocked_by`) — Adopt (`backlog.dependency_source: merged | table | native`, defaulting to `merged` on `issue` and `native` on `project_v2`):** Available on both personal and organization repositories with existing `issues: write` / `issues: read` scopes. `PrerequisiteResolver` hydrates `blockedBy` inside the existing 50-alias `GhClient::get_issue_states_batch` GraphQL query, enforces [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)'s strict `CLOSED (COMPLETED | null)` satisfaction rule (never unblocking on `NOT_PLANNED`, `DUPLICATE`, or redacted private cross-repo blockers), and runs three-color DFS across the merged directed graph to catch hybrid table+native cycles. Stage 6 never deletes historical `blocked_by` edges.
  * **GitHub Issue Types — Defer as control plane; opportunistic read-only enrichment and opt-in org write mapping:** Issue Types are organization-only (`issueType: null` on personal repositories such as `timfpark/fabrica`) and single-valued with org-specific names. Labels and [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) `change_class` remain the universal coordination mechanism. Runners opportunistically inject non-null `issueType.name` into stage prompt metadata at zero API cost and reserve opt-in `backlog.issue_types` mapping for organization repositories with graceful fallback to labels.
  * **GitHub Projects v2 — Optional `BacklogPort` backend (`backlog.backend: issue | project_v2`), default remains `issue`:** Eliminates whole-body Markdown overwrites via per-item GraphQL field updates (`Owner` and `Outcome` `TEXT` fields preserving [ADR 0006](./0006-github-app-agent-identities.md) `[bot]` compatibility) and native drag-and-drop priority ordering. Because Projects v2 field writes are not cross-item transactional CAS, `Claim` and `Decompose` still serialize under `refs/fabrica/locks/backlog` to guarantee repo-wide CONWIP atomicity, while `UpdateOutcome`, `Release`, and `Complete` execute per-item mutations without colliding with unrelated human board edits. GitHub App `[bot]` pools require `organization_projects: write` and therefore support `project_v2` **only on organization-owned projects** (personal repositories stay on `backlog.backend: issue`; `fabrica doctor` fails fast with exit code `1` on unsupported `[bot]` + `User`-project configurations).
* **Backend-agnostic `BacklogPort` and incremental migration:** Evolves `BacklogPort` in `crates/fabrica-core` to accept `BacklogTarget` (`Issue` | `ProjectV2`) instead of a hardcoded `backlog_issue_number: u64`, keeps `fabrica-agent` 100% backend-agnostic per [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md), decouples `backlog.backend` from [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2 `ledger.mode`, and provides a lossless, four-step opt-in migration path (`merged` -> `sync-dependencies` -> `native` -> `project_v2`).

## Context

Fabrica currently coordinates queue priority, prerequisite blocking, and decomposition lineage entirely through custom GitHub Markdown plumbing:

* A central Backlog Issue holding a six-column GFM pipe table (`#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, `Prerequisite`), guarded by a tolerant parser, byte-for-byte surgical row patcher, atomic `refs/fabrica/locks/backlog` Git-ref lease client, three-color DFS cycle detector, and bounded concurrent human UI conflict retries ([ADR 0001](./0001-monorepo-structure.md), [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md), [ADR 0006](./0006-github-app-agent-identities.md)).
* Planned `<!-- fabrica:lineage v=1 parent=#<p> root=#<r> depth=<d> -->` HTML comment markers and shared `insert_row` / `replace_row` / `update_prerequisites` surgical table primitives for automated issue decomposition ([ADR 0011](./0011-automated-issue-decomposition.md), `#168`–`#170`) and proactive backlog grooming (`#135`).

GitHub now exposes four native work-graph primitives that substantially overlap with this custom layer:

1. **Sub-issues API** (`POST/GET /repos/{owner}/{repo}/issues/{n}/sub_issues`, GraphQL `Issue.parent`, `Issue.subIssues`, `Issue.subIssuesSummary`) for native parent-child hierarchy and UI completion rollups.
2. **Issue Dependencies API** (`POST/GET/DELETE /repos/{owner}/{repo}/issues/{n}/dependencies/blocked_by`, GraphQL `Issue.blockedBy` / `Issue.blocking`) for native prerequisite links, server-side cycle rejection, UI "Blocked" badges, and automatic visual unblocking when blockers close.
3. **GitHub Issue Types** (`Organization.issueTypes`, GraphQL `Issue.issueType`, REST `/orgs/{org}/issue-types`) for structured organization-wide work classification (`Bug`, `Feature`, `Task`, custom types).
4. **GitHub Projects v2** (GraphQL `ProjectV2`, `ProjectV2Item`, `updateProjectV2ItemFieldValue`, `updateProjectV2ItemPosition`) for atomic per-item field mutations, native drag-and-drop priority ordering, typed columns, and multi-repo boards (deferred as the *sole* store in [ADR 0001](./0001-monorepo-structure.md)).

Adopting native primitives selectively can remove human maintenance friction (such as editing Markdown `Prerequisite` cells by hand or enduring whole-body last-write-wins overwrites during concurrent web-UI edits), while preserving Fabrica's core invariants:

* **Zero-config personal and organization repository parity:** `timfpark/fabrica` itself is a personal (`User`-owned) repository, and many early adopters trial Fabrica on personal repositories before rolling it out to GitHub Organizations. Features that exist only on organization repositories (Issue Types and GitHub App-accessible Projects v2) must never become mandatory for baseline operation.
* **Strict prerequisite safety:** GitHub's native UI treats *any* closed blocker as unblocked, whereas [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) intentionally refuses to unblock downstream work when a prerequisite is closed as `NOT_PLANNED` or `DUPLICATE`.
* **Trust-boundary and CONWIP guarantees:** [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) marker authorship checks and [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) atomic CONWIP claim fencing must remain intact across every backend and dependency source.

This ADR evaluates all four native GitHub primitives, defines exact adopt/defer/optional-backend boundaries, specifies how `BacklogPort` and `PrerequisiteResolver` evolve within [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md)'s four-kind crate architecture, and establishes an incremental migration path coordinated with `#135` and `#168`–`#170`.

## Decisions

### 1. Capability disposition and personal vs. organization repository matrix

| Native GitHub primitive | Disposition                                                  | Personal repo (`User`)                     | Organization repo (`Organization`) | Extra GitHub App / token scope beyond ADR 0006 baseline  |
|-------------------------|--------------------------------------------------------------|--------------------------------------------|------------------------------------|----------------------------------------------------------|
| **Sub-issues API**      | **Adopt** (dual-write with `fabrica:lineage`, default on)    | Supported                                  | Supported                          | None (`issues: write` / `issues: read`)                  |
| **Issue Dependencies**  | **Adopt** (`backlog.dependency_source: merged` default)      | Supported                                  | Supported                          | None (`issues: write` / `issues: read`)                  |
| **GitHub Issue Types**  | **Defer** as control plane; optional read + opt-in org write | Unsupported (`issueType: null`)            | Supported (org-defined types)      | None (`issues: read` / `issues: write`)                  |
| **GitHub Projects v2**  | **Optional `BacklogPort` backend** (`backlog.backend`)       | Unsupported for GitHub App `[bot]` pools\* | Supported                          | Org App: `organization_projects: write` (PAT: `project`) |

*\*GitHub Apps do not have an installation permission covering user-owned Projects v2 (`User.projectsV2`). User-owned Projects v2 work only with a user `GH_TOKEN` holding the `project` scope, not with [ADR 0006](./0006-github-app-agent-identities.md) `[bot]` App pools.*

### 2. Adopt native Sub-issues for ADR 0011 decomposition (dual-write with `fabrica:lineage`)

**Amendment to [ADR 0011](./0011-automated-issue-decomposition.md):** Extend `materialize_decomposition` (`#170`) and pre-decomposition depth checks to use GitHub's native Sub-issues API while retaining `<!-- fabrica:lineage ... -->` markers.

#### Dual-write contract instead of replacing `fabrica:lineage`

When `decomposition.native_sub_issues: true` (default), `materialize_decomposition` creates each child issue with both its [ADR 0011](./0011-automated-issue-decomposition.md) / [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) markers (`fabrica:idempotency` and `fabrica:lineage`) **and** attaches the child as a native sub-issue of `#<parent>` via `POST /repos/{owner}/{repo}/issues/{parent}/sub_issues` with payload `{"sub_issue_id": <child_database_id>}` (treating HTTP `422` "already a sub-issue of this parent" idempotently as success).

Retaining `fabrica:lineage` alongside native Sub-issues is mandatory for four reasons:

1. **Idempotent crash recovery and spoofing defense ([ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)):** Before reusing an existing child issue on retry after a mid-materialization crash, `materialize_decomposition` verifies that the issue was authored by the runner's trusted agent identity and carries both matching `fabrica:idempotency` and `fabrica:lineage` (`parent=#<parent>`) markers. Any user with triage/write access can reparent a native Sub-issue in the UI; the authored marker preserves an immutable creation audit trail.
2. **O(1) `root` and `depth` lookup:** GraphQL `Issue.parent` exposes only the immediate parent, requiring nested hops to find `root` and `depth`. `fabrica:lineage` keeps root and depth directly readable in the issue body while native `parent` serves as a live cross-check.
3. **Graceful fallback on unsupported hosts:** Older GitHub Enterprise Server (GHES) instances lacking Sub-issues return `404`/`501`/`410`. Dual-writing lets `materialize_decomposition` log `backlog.capability_unavailable` (`capability: "sub_issues"`) once per runner process and succeed via `fabrica:lineage` without losing created child issues.
4. **Human-created hierarchies:** Humans frequently attach native sub-issues manually without writing `fabrica:lineage` comments; reading both surfaces ensures human-created nesting is respected.

#### Effective `max_depth` computation

Before invoking `decomposition`, the runner computes effective nesting depth as:

```text
effective_depth = max(lineage_marker_depth, native_parent_chain_depth)
```

* `lineage_marker_depth`: parsed `depth` from a trusted `fabrica:lineage` marker on `#<issue>` (or `0` if absent).
* `native_parent_chain_depth`: count of non-null ancestors returned by a single bounded GraphQL query traversing `parent { number parent { number parent { number } } }` (3 hops, matching [ADR 0011](./0011-automated-issue-decomposition.md)'s hard ceiling `max_depth <= 2` + 1 without unbounded recursion).
* If `effective_depth >= decomposition.max_depth`, emit `decomposition.skipped` (`reason_code: "max_depth_exceeded"`) and escalate cleanly. Taking `max(...)` prevents runaway fragmentation on human-nested native sub-issues while remaining immune to accidental unlinking of a native parent.

#### Mapping `parent_disposition` to native Sub-issues semantics

| `parent_disposition`    | Native Sub-issues behavior                                                                                                                                                                     | Backlog and parent closure behavior                                                                                                                                                                   |
|-------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `replace_with_children` | Attach `#<c1>..#<cN>` as native sub-issues of `#<parent>`. Closing `#<parent>` preserves all sub-issue links and GitHub's native `subIssuesSummary` completion rollup on `#<parent>`.          | Replace `#<parent>` with `#<c1>..#<cN>` at `#<parent>`'s priority slot in the active `BacklogPort` backend; close `#<parent>` with `state_reason: "not_planned"` (preserving ADR 0004 safety).        |
| `rescope_parent`        | Attach extracted child issues `#<c1>..#<cN>` as native sub-issues of `#<parent>`, keeping `#<parent>` open with narrowed scope and live progress visibility over its extracted children.       | Update `#<parent>`'s scope/outcome and insert `#<c1>..#<cN>` in the active `BacklogPort` backend. **Do not** infer that `#<parent>` is blocked by `#<c_i>` solely from sub-issue attachment.          |

**Explicit separation of hierarchy vs. execution dependency:** Attaching `#<c_i>` as a native sub-issue of `#<parent>` expresses *containment*, never *blocking order*. Under `rescope_parent`, if the rescoped `#<parent>` genuinely cannot start until an extracted child `#<c_i>` merges, the proposal MUST list that child's `local_id` in `parent_depends_on_local`. Omission or `[]` adds no blockers. For the opposite order, the child lists the retained parent's issue number in `depends_on_existing`.

### 3. Adopt native Issue Dependencies (`blocked_by`) with `backlog.dependency_source`

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md):** Add `backlog.dependency_source` (`merged` | `table` | `native`) to `.fabrica/config.yml` and evolve `PrerequisiteResolver` to evaluate native GitHub `blockedBy` dependencies under the same strict satisfaction and cycle-safety invariants as Markdown `Prerequisite` cells.

#### Dependency source modes

| `backlog.dependency_source` | Allowed with `backend: issue` | Allowed with `backend: project_v2` | Stage 1 Tier 3 prerequisite evaluation                                                                                                 |
|-----------------------------|-------------------------------|------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------|
| `merged`                    | **Yes (default)**             | No (config error, exit `1`)        | Union of Markdown `Prerequisite` cell AND native GitHub `blockedBy` on each unclaimed row.                                             |
| `table`                     | Yes                           | No (config error, exit `1`)        | Strict [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) Markdown `Prerequisite` column only; ignores native `blockedBy`.  |
| `native`                    | Yes                           | **Yes (default & required)**       | Native GitHub `blockedBy` relationships only; ignores Markdown `Prerequisite` cell text.                                               |

Defaulting `backlog.backend: issue` to `merged` delivers immediate zero-migration value: repositories using only the Markdown `Prerequisite` column behave identically, while any human who adds a native "Blocked by" link in the GitHub UI gets immediate Stage 1 Tier 3 enforcement without also having to patch the Backlog Issue table.

#### Batched GraphQL hydration and fail-closed evaluation rules

1. **Zero extra round-trips for normal issues:** Extend `GhClient::get_issue_states_batch` (`crates/fabrica-github/src/gh.rs`, chunked at `ISSUE_STATE_BATCH_CHUNK_SIZE = 50`) to accept `include_blocked_by: bool`. When `true` (`merged` or `native`), each issue alias fetches:

   ```graphql
   i42: issueOrPullRequest(number: 42) {
     __typename
     ... on Issue {
       state
       stateReason
       blockedBy(first: 25) {
         totalCount
         pageInfo { hasNextPage endCursor }
         nodes {
           number
           state
           stateReason
           repository { nameWithOwner }
         }
       }
     }
   }
   ```

   For the rare issue where `pageInfo.hasNextPage == true` (>25 blockers), `PrerequisiteResolver` follows cursor pagination for that individual issue (bounded by `DEFAULT_MAX_PAGINATION_PAGES`) so blocker #26 is never silently dropped.
2. **Strict ADR 0004 satisfaction rule (overriding GitHub UI auto-unblock):** A native `blockedBy` issue is **satisfied** if and only if `state == "CLOSED"` and `stateReason` is `"COMPLETED"` or `null` (legacy).
   * `OPEN` -> normal `BlockedOpen` (skip row, no anomaly).
   * `CLOSED` with `NOT_PLANNED` -> **blocked**; emit `backlog.prerequisite_anomaly` (`reason_code: "closed_not_planned"`, `source: "native_blocked_by"`).
   * `CLOSED` with `DUPLICATE` -> **blocked**; emit `backlog.prerequisite_anomaly` (`reason_code: "closed_duplicate"`, `source: "native_blocked_by"`).
   * This prevents an agent from silently building on a cancelled or rejected dependency even when GitHub's native UI removes its "Blocked" badge after a `NOT_PLANNED` close.
3. **Cross-repository `blockedBy` and private-blocker fail-closed guard:** Unlike the Markdown `Prerequisite` column (which rejects cross-repo syntax as `backlog.row_malformed`), GitHub's native `blockedBy` API supports cross-repository blockers (`blocker.repository.nameWithOwner != target_repo`):
   * If a cross-repository blocker node is visible to the runner's token in `blockedBy.nodes`, evaluate its live `(state, stateReason)` with the exact same `CLOSED (COMPLETED | null)` rule (skipping local cycle-graph insertion since cross-repo cycles are already rejected by GitHub's API).
   * If `!pageInfo.hasNextPage` and `blockedBy.totalCount > nodes.len()`, GitHub redacted one or more private cross-repository blockers that the repository-scoped installation token cannot read. `PrerequisiteResolver` MUST **fail closed**: mark the candidate issue ineligible and emit `backlog.prerequisite_anomaly` (`reason_code: "inaccessible_cross_repo_blocker"`, `source: "native_blocked_by"`).
4. **Hybrid three-color DFS cycle detection:** Although GitHub's API rejects cycles within native `blocked_by` edges alone, `merged` mode allows a **hybrid cycle** where `#10` lists `#11` in the Markdown `Prerequisite` column while `#11` carries a native `blockedBy` link to `#10`. `detect_prerequisite_cycles` in `crates/fabrica-core::backlog` therefore runs three-color DFS over the unified same-repo directed graph (`table_edges ∪ same_repo_native_edges`), flagging any participant or transitive dependent with `backlog.prerequisite_anomaly` (`reason_code: "cyclic_prerequisite"`).

#### Write-path and Stage 6 unblocking behavior

* **Decomposition materialization (`#170`):** When `backlog.dependency_source` is `merged` or `native`, `materialize_decomposition` writes native `blocked_by` links via `POST /repos/{owner}/{repo}/issues/{target}/dependencies/blocked_by` (`{"issue_id": <blocker_database_id>}`) for every `depends_on_local`, `depends_on_existing`, and `downstream_prerequisite_rewrites` edge (ignoring duplicate-edge `422`s idempotently). Under `replace_with_children`, after adding replacement child `blocked_by` edges on a downstream issue, it removes the superseded `#<parent>` native `blocked_by` edge via `DELETE /repos/{owner}/{repo}/issues/{downstream}/dependencies/blocked_by/{parent_database_id}` (ignoring `404` idempotently) so closing `#<parent>` as `not_planned` does not leave a permanent `closed_not_planned` anomaly on the downstream issue.
* **Stage 6 completion (and Stage 1 closed-row reconciliation):**
  * **Preserve native `blocked_by` edges as audit history:** Stage 6 MUST NEVER delete native `blocked_by` edges when an issue closes `COMPLETED`. GitHub retains closed dependency edges for traceability while automatically clearing the UI "Blocked" state.
  * **Markdown `Prerequisite` stripping (`backend: issue`):**
    * In `table` mode: unchanged [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) behavior (remove row `#<n>`, strip `#<n>` from dependent rows' `Prerequisite` cells, transition unowned `Blocked on prerequisites` rows to `Ready for implementation` when their last prerequisite is cleared).
    * In `merged` mode: remove row `#<n>` and strip `#<n>` from dependent rows' Markdown `Prerequisite` cells as before, **but** before transitioning an unowned dependent row's `Outcome` from `Blocked on prerequisites` to `Ready for implementation`, check whether that row still has any unsatisfied native `blockedBy` blockers (prefetched before lock acquisition so critical-section hold time stays minimal). If unsatisfied native blockers remain, keep `Outcome: Blocked on prerequisites`; otherwise transition to `Ready for implementation`.
    * In `native` mode: remove row `#<n>` only (no `Prerequisite` cell rewriting). Optional best-effort `Outcome` updates on newly unblocked rows are non-blocking because Stage 1 eligibility never parses `Outcome` prose.
  * **Projects v2 (`backend: project_v2`):** Stage 6 only applies `backlog.project_v2.on_complete` to the completed item; zero global dependent-row rewrites are required because GitHub resolves native `blocked_by` completion automatically.

### 4. Defer GitHub Issue Types as control plane; allow opportunistic enrichment

GitHub Issue Types (`Organization.issueTypes`, `Issue.issueType`) are **organization-only** (`issueType` is always `null` on personal repositories including `timfpark/fabrica`), single-valued per issue, and carry organization-custom names rather than a universal cross-repo enum.

* **Defer as a control-plane or eligibility primitive:** Fabrica will NOT replace its coordination labels (`needs-triage`, `needs-clarification`, `needs-human`, `needs-review`, `blocked`, `require-human-merge`, `needs-decomposition`, `fabrica:backlog`) or [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)'s Stage 2 `change_class` (`bug_fix` | `feature` | `refactor` | `docs_only` | `config_or_ci`) with GitHub Issue Types. Labels remain the single portable state taxonomy across personal and organization repositories.
* **Adopt zero-cost read-only prompt enrichment:** Whenever `GhClient` fetches an issue for Stages 2, 3, 4, or `decomposition`, if `issue.issue_type.name` is present and non-null, include `Issue type: <name>` inside the `<untrusted_issue_metadata>` block. Stage 2 `readiness` can use organization-assigned types (e.g., `Bug`, `ADR`, `Feature`) as an advisory signal for `change_class` and scope validation without any extra API call or hard dependency.
* **Reserve optional opt-in org write mapping (`backlog.issue_types`):** Disabled by default (`enabled: false`). When enabled on an organization repository:
  * Stage 7 follow-up creation (`followup_map`, e.g., `bug: Bug`, `enhancement: Feature`, `chore: Task`) passes `type` on `POST /repos/{owner}/{repo}/issues` **in addition to** [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)'s `bug` label and `needs-triage` label (never replacing labels).
  * ADR 0011 `materialize_decomposition` copies the parent's `issueType` to newly created children when `inherit_on_decompose: true` and the parent has a non-null type.
  * On personal repositories (`owner.__typename == "User"`) or when a configured type name is missing from `GET /orgs/{org}/issue-types`, startup/`fabrica doctor` emits a single `backlog.capability_unavailable` (`capability: "issue_types"`) warning and degrades cleanly to labels.

### 5. Optional Projects v2 `BacklogPort` backend (`backlog.backend: project_v2`)

**Amendment to [ADR 0001](./0001-monorepo-structure.md), [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md), and [ADR 0006](./0006-github-app-agent-identities.md):** Preserve the central Markdown Backlog Issue (`backlog.backend: issue`) as the zero-config default, and authorize `backlog.backend: project_v2` as an explicit opt-in `BacklogPort` implementation for organization repositories.

#### Field schema and bot-safe ownership

To stay 100% compatible with [ADR 0006](./0006-github-app-agent-identities.md) GitHub App `[bot]` identities (which cannot be placed in GitHub's native `Assignees` field), `GitHubProjectV2BacklogAdapter` maps queue metadata onto typed Project v2 custom fields with configurable names and canonical defaults:

| Logical concept | Config key                            | Default field name | Required Project v2 field type | Semantics                                                                                                       |
|-----------------|---------------------------------------|--------------------|--------------------------------|-----------------------------------------------------------------------------------------------------------------|
| `Owner`         | `backlog.project_v2.owner_field`      | `Owner`            | `TEXT` (required)              | Empty or `@<login>` (case-insensitive normalized); authoritative claim & CONWIP accounting gate                 |
| `Outcome`       | `backlog.project_v2.outcome_field`    | `Outcome`          | `TEXT` (required)              | Single-line ADR 0004 lifecycle status text (capped at 200 chars; never parsed for eligibility)                  |
| `Subsystems`    | `backlog.project_v2.subsystems_field` | `Subsystems`       | `TEXT` (optional)              | Comma-separated subsystem tags; falls back to issue labels if field is absent                                   |
| `Status`        | `backlog.project_v2.status_field`     | `null` (optional)  | `SINGLE_SELECT` (optional)     | Optional board column filter (`eligible_statuses`) and transition targets (`in_progress_status`, `done_status`) |

* **Priority order:** Determined directly by the GraphQL `projectV2.items` list order (managed by humans via native drag-and-drop in the GitHub Projects UI).
* **Multi-repo project filtering:** A single organization Project v2 may contain issues from multiple repositories, draft issues, and pull requests. `GitHubProjectV2BacklogAdapter` filters strictly to non-archived items where `content.__typename == "Issue"` and `content.repository.nameWithOwner` equals the runner's target `repo` (case-insensitive), ignoring draft items, PR items, and other repositories' issues without error.
* **Completion behavior (`on_complete`):** Supports `archive` (default; calls `archiveProjectV2Item`), `remove` (calls `deleteProjectV2Item`, mirroring Markdown row removal), or `set_status` (requires `status_field` + `done_status`, updates `Status` and clears `Owner` so completed items stop counting toward CONWIP).

#### CONWIP atomicity and locking posture in Projects v2

Projects v2 eliminates **whole-body Markdown overwrite conflicts**, but **does not eliminate multi-agent claim races or CONWIP cap races**: `updateProjectV2ItemFieldValue` is atomic per single field on one item, not compare-and-swap (CAS) and not transactional across multiple items. Two `[bot]` agents scanning concurrently could both read `Owner == ""` and `active_conwip == 2 < 3`, then both write their own `@<login>` or exceed `limits.max_active_backlog_items`.

`GitHubProjectV2BacklogAdapter` therefore applies **hybrid locking**:

* **`Claim` and `Decompose` (`replace_row` / `insert_row`):** MUST acquire `refs/fabrica/locks/backlog` ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) Section 4). Inside the lock:
  1. Re-fetch project items for `repo` (confirming target item `Owner` is empty or `@<agent>` and counting repo-scoped active owned items + `extra_pr_only_count < limits.max_active_backlog_items`).
  2. Re-fetch live individual issue `#<n>` uncached (confirming `OPEN`, no blocking labels, actor-appropriate assignees).
  3. Execute `updateProjectV2ItemFieldValue` for `Owner` (and `Outcome`, plus optional `in_progress_status`), followed by a single-item read-back verification (`node(id: $itemId)`) to catch the narrow case where a human simultaneously typed a different owner into the exact same cell.
  4. For `Decompose`, add created children via `addProjectV2ItemById`, position them at `#<parent>`'s exact slot via `updateProjectV2ItemPosition(projectId, itemId, afterId)`, and archive/remove `#<parent>` (on `replace_with_children`) inside the lock.
* **`UpdateOutcome`, `Release`, and `Complete`:** Execute per-item GraphQL mutations (`updateProjectV2ItemFieldValue`, `archiveProjectV2Item`, or `deleteProjectV2Item`) **without** acquiring `refs/fabrica/locks/backlog`, using a pre-write single-item `Owner == @<agent>` fencing check on `UpdateOutcome` and `Release`. Because `Release` and `Complete` strictly *free* CONWIP capacity, running them lock-free cannot violate the upper CONWIP cap, avoids contending with unrelated human drag-and-drop edits, and keeps lock pressure minimal.

#### Permissions, pagination, rate limits, and ADR 0007 Phase 2 coexistence

* **GitHub App & token scopes ([ADR 0006](./0006-github-app-agent-identities.md) amendment):**
  * Baseline `fabrica pool provision` manifests remain unchanged (`contents: write`, `issues: write`, `pull_requests: write`, `actions: write`, `metadata: read`) so teams on `backlog.backend: issue` do not grant unnecessary organization scopes.
  * Opting into `backlog.backend: project_v2` on an organization repository requires adding organization permission **`organization_projects: write`** to the agent GitHub Apps (supported via an optional `--with-projects` flag in `fabrica pool provision` or manual App settings update) or `project` scope on `GH_TOKEN` machine-user accounts.
  * **Personal repository guard:** Because GitHub Apps cannot access `User`-owned Projects v2, startup preflight and `fabrica doctor` verify `project_owner_type` and actor type. If a `[bot]` GitHub App targets a `User`-owned Project v2, the runner MUST fail fast with exit code `1` (per [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)) directing the operator to use `backlog.backend: issue` (or move the repository/project to an Organization).
* **GraphQL pagination and rate-limit bounds:**
  * Paginate `projectV2.items(first: 50, after: $cursor)` hydrating item `id`, `fieldValues(first: 10)`, and `content { ... on Issue { number state stateReason repository { nameWithOwner } blockedBy(first: 25) { ... } } }` in a **single GraphQL query per page** (no secondary per-issue state batch needed).
  * Cap scans at `backlog.project_v2.max_items` (default `250`, hard ceiling `1000`, i.e., `<= 5` pages by default / `<= 20` pages max), emitting `backlog.project_scan_truncated` (`warn`) if `pageInfo.hasNextPage` remains `true` at the cap.
  * Cache resolved `project_id`, `owner_field_id`, `outcome_field_id`, `subsystems_field_id`, and `status_field_id` / option IDs at startup, refreshing once on `NOT_FOUND` before failing safely.
* **Orthogonality with [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2 (`ledger.mode: api`):**
  * `backlog.backend` (`issue` | `project_v2`) selects the **human-visible GitHub backlog surface**; `ledger.mode` (`github` | `api`) selects the **coordination and write-dispatch mechanism**.
  * In Phase 1 (`ledger.mode: github`), runners invoke `BacklogPort` directly against either `GitHubIssueBacklogAdapter` or `GitHubProjectV2BacklogAdapter`.
  * In Phase 2 (`ledger.mode: api`), `fabrica-telemetry-api` handles transactional claims and CONWIP centrally (`POST /v1/ledger/claims`) and projects state asynchronously via `github_outbox` into whichever `backlog.backend` the repository configures—with `project_v2` avoiding whole-body conflict reconciliation altogether.

### 6. `BacklogPort`, `PrerequisiteResolver`, and `.fabrica/config.yml` evolution

#### Crate-boundary-compliant port evolution ([ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

1. **`crates/fabrica-core` (`Contract`, I/O-free):**
   * Introduce `BacklogTarget`:
     * `BacklogTarget::Issue { issue_number: u64 }`
     * `BacklogTarget::ProjectV2 { owner: ProjectOwner, number: u64 }` (where `ProjectOwner` is `Organization(String) | User(String)`).
   * Refactor `BacklogPort` methods (`scan_backlog`, `apply_mutation`, `apply_claim_mutation`, `list_owned_backlog_issues`) to accept `target: &BacklogTarget` instead of `backlog_issue_number: u64`, and generalize `BacklogScanResult` to carry either `MarkdownSchemaError(BacklogSchemaError)` or `BackendError { reason_code: String, details: String }` (for missing Project v2 fields/permissions).
   * Extend `BacklogMutation` with the [ADR 0011](./0011-automated-issue-decomposition.md) primitives (`InsertRow`, `ReplaceRow`, `UpdatePrerequisites`, `Decompose`) so both backends share one contract.
   * Add `DependencySource` (`Merged` | `Table` | `Native`), `PrerequisiteRef` (`LocalIssue(u64)` | `CrossRepoIssue { repo, number }` | `InaccessibleCrossRepo { count }`), and unified `detect_prerequisite_cycles` over merged `(table_edges, native_edges)`.
   * Add `BacklogBackend`, `ProjectV2BacklogConfig`, `ProjectV2CompleteAction`, and `IssueTypesConfig` to `BacklogConfig`, plus `native_sub_issues: bool` to `DecompositionConfig`.
2. **`crates/fabrica-github` (`Implementation`):**
   * Extend `GhClient` with `get_issue_states_batch(..., include_blocked_by: bool)`, `add_sub_issue`, `get_parent_chain`, `add_blocked_by`, `remove_blocked_by`, `probe_work_graph_capabilities`, and Projects v2 GraphQL read/write helpers.
   * Keep `GitHubIssueBacklogAdapter` (`backlog.backend: issue`, wired with `BacklogCoordinator` + `PrerequisiteResolver`) and add `GitHubProjectV2BacklogAdapter` (`backlog.backend: project_v2`, wired with `BacklogLockClient` + `PrerequisiteResolver`).
3. **`crates/fabrica-agent` (`Implementation`):**
   * Remains 100% backend-agnostic, operating solely on `BacklogPort`, `BacklogTarget`, and `BacklogMutation` (with zero Markdown-table or Projects-v2 awareness).
4. **`crates/fabrica-runner` (`Binary` composition root):**
   * Runs `probe_work_graph_capabilities` during startup preflight and `fabrica doctor`, resolves `BacklogTarget`, selects `GitHubIssueBacklogAdapter` or `GitHubProjectV2BacklogAdapter`, and injects `Arc<dyn BacklogPort>` into `fabrica-agent`.

#### Capability detection and fail-fast vs. graceful-fallback contract

| Requested capability / setting          | Behavior when unavailable (personal repo, missing scope, or older GHES)                                                                      |
|-----------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------|
| `backlog.backend: project_v2`           | **Fail fast** (exit `1`) in startup preflight and `fabrica doctor` with exact missing permission/field/owner diagnosis.                      |
| `backlog.dependency_source: native`     | **Fail fast** (exit `1`) if GraphQL `blockedBy` is unsupported by the target GitHub host.                                                    |
| `backlog.dependency_source: merged`     | **Graceful fallback:** emit one `backlog.capability_unavailable` (`capability: "blocked_by"`, `warn`) per run and evaluate `table` edges.    |
| `decomposition.native_sub_issues: true` | **Graceful fallback:** emit one `backlog.capability_unavailable` (`capability: "sub_issues"`, `warn`) per run and rely on `fabrica:lineage`. |
| `backlog.issue_types.enabled: true`     | **Graceful fallback:** emit one `backlog.capability_unavailable` (`capability: "issue_types"`, `warn`) per run and rely on labels.           |

#### Backward-compatible `.fabrica/config.yml` (`version: 1`) extensions

```yaml
# Optional additive extensions to .fabrica/config.yml (version: 1)
backlog:
  backend: issue                   # issue (default) | project_v2
  dependency_source: merged        # merged (default for issue) | table | native (default & required for project_v2)
  label: fabrica:backlog           # Used when backend: issue
  issue: null                      # Optional explicit Backlog Issue number when backend: issue
  project_v2:                      # Required when backend: project_v2
    owner: null                    # Org (or user) login; defaults to repository owner
    number: null                   # Positive integer Project v2 number
    owner_field: Owner             # Required TEXT field (`@<login>`, bot-safe)
    outcome_field: Outcome         # Required TEXT field (ADR 0004 status text)
    subsystems_field: Subsystems   # Optional TEXT field (falls back to issue labels)
    status_field: null             # Optional SINGLE_SELECT field name (e.g., "Status")
    eligible_statuses: []          # Optional status option names eligible for Stage 1 Tier 3
    in_progress_status: null       # Optional status option set on claim
    done_status: null              # Optional status option set on completion
    on_complete: archive           # archive (default) | remove | set_status
    max_items: 250                 # Bounded pagination safety cap (1..=1000)
  issue_types:
    enabled: false                 # Opt-in write mapping (org repositories only)
    inherit_on_decompose: true     # Copy parent issueType to decomposed children when set
    followup_map: {}               # Optional Stage 7 follow-up kind -> org Issue Type name

decomposition:
  native_sub_issues: true          # Dual-write native Sub-issues alongside fabrica:lineage markers
```

Validation rules enforced at config load:

* `backlog.backend: project_v2` requires `backlog.project_v2.number >= 1`, defaults omitted `backlog.dependency_source` to `native`, and rejects explicit `table` or `merged` with a config validation error.
* `backlog.project_v2.on_complete: set_status` requires non-empty `status_field` and `done_status`.
* `backlog.project_v2.max_items` must lie in `1..=1000`.
* Existing configurations specifying only `backlog.label` and `backlog.issue` require zero edits.

#### Additive structured NDJSON telemetry (`telemetry_schema_version: 1`)

* `backlog.capability_unavailable` (`warn`): `capability` (`sub_issues` | `blocked_by` | `issue_types` | `project_v2`), `repo_owner_type` (`User` | `Organization`), `fallback`, `details` (emitted at most once per capability per runner process).
* `backlog.project_scan_truncated` (`warn`): `project_number`, `scanned_items`, `max_items`.
* Additive optional `source` field (`"table"` | `"native_blocked_by"`) on existing `backlog.prerequisite_anomaly` events.

### 7. Incremental migration and human workflow UX

Existing Markdown Backlog Issue adopters can adopt native GitHub work-graph features at their own pace without big-bang cutovers or loss of human editability:

1. **Step 0 — Zero-config upgrade (default):** Upgrade `fabrica` with no `.fabrica/config.yml` edits. `backend: issue`, `dependency_source: merged`, and `decomposition.native_sub_issues: true` take effect seamlessly. Existing tables continue working byte-for-byte, native `blocked_by` edges created in the GitHub UI are enforced immediately, and newly approved ADR 0011 decompositions populate native Sub-issues and `blocked_by`.
2. **Step 1 — Backfill native dependencies (optional):** Run `fabrica backlog sync-dependencies [--apply]` (dry-run by default) to idempotently create native `blocked_by` links for every valid `Prerequisite` entry currently in the Backlog Issue table without altering the table.
3. **Step 2 — Retire manual `Prerequisite` cell editing (optional):** Set `backlog.dependency_source: native` in `.fabrica/config.yml`. Humans keep the familiar single-page Markdown Backlog Issue for priority order while managing blocking relationships solely through GitHub's native UI and "Blocked" badges.
4. **Step 3 — Adopt Projects v2 (optional, organization repositories):** Add `organization_projects: write` to the agent GitHub App pool, create a Project v2 with `Owner` (`TEXT`) and `Outcome` (`TEXT`) fields, run `fabrica backlog migrate-to-project --project <n> [--apply]` (dry-run by default) to import open rows in exact priority order, copy `Owner`/`Outcome`/`Subsystems`, and sync prerequisites to native `blocked_by`, then merge a human-reviewed PR setting `backlog.backend: project_v2` in `.fabrica/config.yml`.
5. **Lossless rollback:** Because individual issues, labels, native Sub-issues, and native `blocked_by` edges live on GitHub Issues independently of the queue backend, reverting `.fabrica/config.yml` back to `backlog.backend: issue` is always safe and non-destructive.

## Alternatives considered

### 1. Replace `fabrica:lineage` completely with native Sub-issues

Dropping `fabrica:lineage` comments would eliminate one HTML comment marker kind from [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md). We rejected full replacement because native Sub-issues are mutable by any user with triage/write access (weakening `materialize_decomposition`'s crash-recovery trust check), do not expose `root` or `depth` in O(1) without chained GraphQL hops, and would break decomposition on older GHES instances that lack the Sub-issues API. Dual-writing gives humans full native UI rollups while preserving deterministic safety.

### 2. Replace the Markdown Backlog Issue outright with Projects v2

Making Projects v2 the sole backlog store would remove the Markdown table parser, surgical patcher, and body-conflict reconciliation code. We rejected this because GitHub App `[bot]` pools—Fabrica's primary automated identity model ([ADR 0006](./0006-github-app-agent-identities.md))—cannot access personal (`User`-owned) Projects v2, which would immediately break `timfpark/fabrica` and every personal-repo adopter, and because forcing organization-level project provisioning and extra App scopes raises adoption friction unnecessarily.

### 3. Eliminate `refs/fabrica/locks/backlog` entirely when using `backlog.backend: project_v2`

Relying solely on per-item `updateProjectV2ItemFieldValue` calls without a claiming lock would avoid Git-ref lock operations on Projects v2. We rejected lock-free claiming because Projects v2 exposes no compare-and-swap precondition on field updates and no cross-item transaction to enforce `limits.max_active_backlog_items`; concurrent `[bot]` polls would double-claim items and breach CONWIP caps. Restricting `refs/fabrica/locks/backlog` to `Claim` and `Decompose` while running `UpdateOutcome`, `Release`, and `Complete` per-item captures Projects v2's concurrency wins without sacrificing correctness.

### 4. Trust GitHub's native UI unblocking on any closed `blocked_by` issue

Accepting any `CLOSED` native blocker (regardless of `stateReason`) would match GitHub's visual "Blocked" badge directly. We rejected this because closing a prerequisite issue as `NOT_PLANNED` or `DUPLICATE` indicates a cancelled or redirected foundation; automatically claiming downstream work before a human re-scopes or repoints the dependency wastes agent cycles and produces invalid PRs, contradicting [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) Section 3.

### 5. Use GitHub Issue Types to replace labels or ADR 0010 `change_class`

Mapping Fabrica workflow states or test-validity change classes onto GitHub Issue Types would leverage typed org schemas. We rejected this because Issue Types are unavailable on personal repositories, are single-valued (incapable of representing orthogonal states like `needs-review` + `require-human-merge`), and lack standardized cross-organization names.

## Consequences

### Positive

* **Immediate work-graph UX gains on personal and organization repos alike:** Both personal (`timfpark/fabrica`) and organization repositories gain native Sub-issues hierarchy/progress rollups and native `blocked_by` enforcement with zero new GitHub App scopes and zero breaking config changes.
* **No silent weakening of prerequisite or security invariants:** `NOT_PLANNED` / `DUPLICATE` blockers, redacted private cross-repo blockers, hybrid `merged`-mode cycles, and spoofed decomposition retries are all handled fail-closed under unified [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) and [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) rules.
* **Clean escape hatch for larger organization teams:** Organizations experiencing frequent concurrent human Backlog UI edits or wanting drag-and-drop multi-repo boards can opt into `backlog.backend: project_v2` behind the same `BacklogPort` contract without disrupting `fabrica-agent` or [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2.
* **Zero API call explosion:** Piggybacking `blockedBy` onto the existing 50-alias GraphQL batch query (`get_issue_states_batch`) and hydrating Projects v2 items + `blockedBy` in a single paginated GraphQL query keeps Stage 1 polling well within GitHub rate limits.

### Trade-offs and operational considerations

* **Dual-surface maintenance during `merged` mode:** Teams running `backlog.backend: issue` with `dependency_source: merged` can have dependencies expressed in both the Markdown `Prerequisite` column and native `blocked_by`. Providing `fabrica backlog sync-dependencies` and `dependency_source: native` gives teams a clean path to a single dependency surface whenever they choose.
* **Two `BacklogPort` implementations to maintain and test:** Introducing `GitHubProjectV2BacklogAdapter` alongside `GitHubIssueBacklogAdapter` requires shared `BacklogPort` conformance tests in `crates/fabrica-runner/tests/` per [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md).
* **Personal vs. organization feature asymmetry:** Organization-only features (`project_v2` with GitHub App pools and `issue_types`) are explicitly gated by capability probes and documented clearly in `fabrica doctor` so personal-repo users never hit opaque GraphQL `FORBIDDEN` errors.

## Follow-up decisions

Recommended implementation sequence coordinated with `#135` and `#168`–`#170`:

1. **Core contracts and `PrerequisiteResolver` native `blocked_by` support (`fabrica-core`, `fabrica-github`, `fabrica-runner`):**
   * Add `BacklogTarget`, `DependencySource`, `PrerequisiteRef`, `BacklogBackend`, `ProjectV2BacklogConfig`, `IssueTypesConfig`, and `decomposition.native_sub_issues` to `crates/fabrica-core`.
   * Refactor `BacklogPort` to take `&BacklogTarget`, extend `GhClient::get_issue_states_batch` with batched `blockedBy` hydration + overflow pagination, enforce fail-closed cross-repo redaction and hybrid three-color DFS cycle detection, and add startup/`fabrica doctor` capability probes.
   * Update Stage 6 `merged`-mode `Outcome` unblocking check and inject non-null `issueType.name` into stage prompt metadata.
2. **Native Sub-issues and `blocked_by` dual-write in ADR 0011 decomposition (`#169`, `#170`):**
   * Implement `max(lineage_marker_depth, native_parent_chain_depth)` in `#169` and dual-write `add_sub_issue` + `add_blocked_by` / `remove_blocked_by` (plus optional `issue_types.inherit_on_decompose`) in `#170`'s `materialize_decomposition`.
3. **Optional `GitHubProjectV2BacklogAdapter` and CLI migration helpers (`fabrica-github`, `fabrica-runner`):**
   * Implement `GitHubProjectV2BacklogAdapter` (GraphQL pagination, field-ID caching, hybrid `refs/fabrica/locks/backlog` on `Claim`/`Decompose`, per-item mutations on `UpdateOutcome`/`Release`/`Complete`, and `BacklogPort` conformance tests).
   * Add `--with-projects` optional permission support to `fabrica pool provision`, optional `backlog.issue_types.followup_map` writes in Stage 7, and dry-run-by-default `fabrica backlog sync-dependencies` / `fabrica backlog migrate-to-project` CLI subcommands.
4. **Proactive Backlog Grooming integration (`#135`):**
   * Ensure `#135`'s grooming topology consumes `BacklogPort` and `PrerequisiteResolver` through `&BacklogTarget` so grooming works identically across `issue` and `project_v2` backends.
