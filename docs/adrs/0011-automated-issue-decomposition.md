---
title: "ADR 0011: Automated Issue Decomposition and Backlog Split Protocol"
description: Defines a trigger-agnostic single-issue decomposition contract, cross-model split critique, human sign-off and decline tracking, shared ADR 0004 Backlog row-replacement primitives, and guardrails/observability for splitting oversized backlog items
author: Tim Park
ms.date: 2026-12-12
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
  - observability
keywords:
  - adr
  - issue decomposition
  - backlog
  - cross-model critique
  - human approval
  - dag
  - observability
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-12); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds optional automated decomposition on Stage 2 `too_complex` and `needs-decomposition`, extends `.fabrica/config.yml`, and adds `needs-decomposition` to the label taxonomy), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds `decomposition` and `decomposition_critique` stage templates, JSON output contracts, proposal/decline/lineage comment markers, and `decomposition.*` NDJSON events), and [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (adds shared `insert_row`, `replace_row`, and `update_prerequisites` surgical Backlog mutation primitives, `decompose` / `groom` lock purposes, pre-write duplicate/cycle invariants, and semantic post-write verification predicates); amended 2026-12-14 by [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) (dual-writes native GitHub Sub-issues and `blocked_by` edges in `materialize_decomposition`, computes `max_depth` across both `fabrica:lineage` and native `parent` chains, and defines native Sub-issues semantics for `replace_with_children` and `rescope_parent`); amended 2026-12-17 by [ADR 0028](./0028-composable-workflow-topologies.md) (read-only grooming pilot); amended 2026-12-18 by [ADR 0031](./0031-backlog-grooming.md) (proactive approval and shared proposal history).
* Subsystems: `agent`, `backlog`, `config`, `observability`
* **Trigger-agnostic single-issue decomposition contract:** Decomposition is defined as a composable, read-only capability (`DecompositionRequest` -> `DecompositionProposal`) rather than a hardcoded Stage 2 branch. It supports three triggers under one audited contract:
  1. *Reactive Stage 2 `too_complex`*: when `decomposition.mode: auto` and Stage 2 (`readiness`) returns `verdict: "too_complex"`, consuming Stage 2's `complexity_rationale` and `suggested_subtasks`.
  2. *Reactive human label (`needs-decomposition`)*: when `decomposition.mode` is `manual` or `auto` and an authorized human applies `needs-decomposition` to an issue, bypassing Stage 2 and running read-only against `origin/main`.
  3. *Planned proactive Backlog Grooming (`#135`)*: first return a validated `DecompositionProposal` for a read-only preview of an upcoming `Ready` or `Blocked` row, without claiming or mutating the issue ([ADR 0028](./0028-composable-workflow-topologies.md)).
* **Structured output contract with open design decisions and cross-model split critique:** A read-only `decomposition` Copilot CLI stage (`schema_version: 1`) emits bounded child stories (with local DAG keys, acceptance criteria, subsystem tags, estimated review surface, and `downstream_prerequisite_rewrites`), `parent_disposition` (`replace_with_children` or `rescope_parent`), and explicit `open_design_decisions` (options, trade-offs, and recommended default). When `decomposition.require_critique: true` (default), an independent cross-model `decomposition_critique` stage audits the split for vertical-slice integrity (rejecting layer-only cuts that defer integration risk), contract/storage boundaries, ADR alignment, and DAG completeness, with a bounded revision loop (`max_critique_rounds`, default `1`).
* **Human-in-the-loop sign-off and persistent decline tracking:** Agents never create child issues or rewrite Backlog rows without explicit authorized-human approval (non-bot user with repository `write`, `maintain`, or `admin` permission, matching [ADR 0002](./0002-issue-agent-lifecycle.md) Stage 6). Approved splits materialize deterministically without LLM calls, using `fabrica:idempotency` markers for crash-safe child creation. Declined splits record a hash-pinned `fabrica:decomposition-declined` marker so neither Stage 2 nor `#135` re-proposes the same split unless the issue body or governing ADRs change or a human re-applies `needs-decomposition`.
* **Shared ADR 0004 surgical Backlog mutation primitives:** Extends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) with `insert_row`, `replace_row`, and `update_prerequisites` (shared with `#135`), executed atomically under `refs/fabrica/locks/backlog` with pre-write duplicate-row and three-color DFS cycle checks, byte-for-byte preservation of untouched rows, and semantic post-write verification with bounded conflict retry.
* **Hard caps, lineage traceability, and opt-in rollout:** Enforces `min_children: 2`, `max_children: 5` (hard ceiling `8`), `max_depth: 1` (hard ceiling `2`, tracked via `fabrica:lineage` markers), `max_proposals_per_issue: 2`, per-stage timeouts, credit ceilings, and canonical `decomposition.*` NDJSON telemetry. Defaults `decomposition.mode: off` so existing adopters remain unaffected until enabled.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) Stage 2 (`readiness`) bounces oversized or overly complex issues (`verdict: "too_complex"`, with optional `suggested_subtasks` per [ADR 0003](./0003-stage-prompts-contracts-observability.md)) back to humans with `needs-clarification` so every implementation PR remains small and reviewable. That guardrail protects review quality, but it leaves humans to manually draft child issues, wire inter-child prerequisites, update downstream rows in the central Backlog Issue, and resolve hidden design trade-offs.

Two distinct operational needs motivate automating the drafting and transition mechanics while keeping humans in control of scope and design decisions:

1. **Reactive recovery at Stage 2 or on human request:** When Stage 2 detects an oversized issue—or when a human explicitly flags a large issue with `needs-decomposition`—an agent with read-only access to the codebase and ADRs on `origin/main` can draft concrete, independently reviewable child stories, map downstream prerequisite rewrites, and surface open design decisions for one-step human approval.
2. **Proactive grooming before claiming (`#135`):** The planned Backlog Grooming topology (`#135`, built on `#129`'s composable workflow primitives) will periodically inspect upcoming `Ready` and `Blocked` Backlog rows for oversized deliverables or drift against newly accepted ADRs *before* an implementation agent wastes a claim and readiness cycle. Designing decomposition as a trigger-agnostic capability lets reactive Stage 2 and proactive `#135` share one audited schema, cross-model critique gate, and Backlog mutation engine.

Because splitting a parent issue into child issues and rewiring downstream prerequisites mutates the central Backlog Issue table, the protocol must preserve every structural invariant from [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md): no duplicate issue numbers, no prerequisite cycles, byte-for-byte preservation of untouched rows and human prose, atomic `refs/fabrica/locks/backlog` locking, and semantic post-write verification.

## Decisions

### 1. Trigger-agnostic lifecycle placement and boundary with `#135`

#### Composable single-issue decomposition contract

Decomposition is modeled in `fabrica-core` and `fabrica-agent` as a self-contained, read-only planning pipeline (`DecompositionRequest` -> `DecompositionProposal`) paired with a deterministic, LLM-free materialization engine (`materialize_decomposition`):

* **`DecompositionRequest`** captures:
  * `issue_number`: target parent issue number.
  * `trigger_source`: `"stage2_too_complex" | "manual_label" | "proactive_grooming"`.
  * `delivery_surface`: `"parent_issue_comment" | "grooming_proposal_bundle"`.
  * `seed_rationale` (optional): Stage 2 `complexity_rationale` or `#135` sizing/ADR-drift findings.
  * `seed_subtasks` (optional): Stage 2 `suggested_subtasks` outlines from [ADR 0003](./0003-stage-prompts-contracts-observability.md).
  * `backlog_snapshot`: parsed current Backlog table (for downstream prerequisite discovery and cycle validation).
* **`DecompositionProposal`** captures the validated, critique-audited split plan, deterministic `proposal_id`, parent issue content hash, governing ADR tree SHA, and rendered Markdown presentation.

This separation establishes a clean scope boundary with `#129` and `#135`:

| Concern                                                                                           | Owner                                   |
|---------------------------------------------------------------------------------------------------|-----------------------------------------|
| Single-issue sizing rubric, child drafting, open design decisions, cross-model split critique     | This ADR (`#18`)                        |
| Proposal/decline markers, authorized-human sign-off parsing, idempotent child creation            | This ADR (`#18`)                        |
| Shared ADR 0004 surgical Backlog primitives (`insert_row`, `replace_row`, `update_prerequisites`) | This ADR (`#18`), reused by `#135`      |
| Repository-wide queue scanning, ADR-drift detection, hygiene, batched grooming approval UI        | Backlog Grooming topology (`#135`)      |
| Generic multi-topology scheduling, watermarks, and workflow composition primitives                | Composable Workflow Topologies (`#129`) |

#### Three supported triggers

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md):** Add `decomposition.mode` (`off | manual | auto`, default `off`) to `.fabrica/config.yml` and add `needs-decomposition` to the standard label taxonomy.

| Trigger               | Active when `decomposition.mode` is | Entry path                                                                                                                                              | Delivery surface           |
|-----------------------|-------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------|----------------------------|
| Stage 2 `too_complex` | `auto`                              | After Stage 2 returns `verdict: "too_complex"` (passing `complexity_rationale` and `suggested_subtasks` as seeds), before releasing the Backlog row     | `parent_issue_comment`     |
| `needs-decomposition` | `manual` or `auto`                  | Stage 1 claims an open issue carrying `needs-decomposition` (skipping Stage 2 readiness and worktree creation; running read-only against `origin/main`) | `parent_issue_comment`     |
| Proactive (`#135`)    | `manual` or `auto`                  | Invoked as a sub-workflow by `#135` on an upcoming `Ready` or `Blocked` Backlog row without claiming the issue or mutating its labels                   | `grooming_proposal_bundle` |

When `decomposition.mode: off`, Stage 2 `too_complex` preserves its exact [ADR 0002](./0002-issue-agent-lifecycle.md) behavior (post `complexity_rationale` and `suggested_subtasks`, apply `needs-clarification`, assign human owner, clear Backlog `Owner`) and `needs-decomposition` is ignored.

#### Label taxonomy addition

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md) Section 5:** Add one optional coordination label:

| Label                 | Applied by       | Meaning                                                                                                   |
|-----------------------|------------------|-----------------------------------------------------------------------------------------------------------|
| `needs-decomposition` | Human / triager  | Requests automated split drafting for an issue; blocks normal implementation claims until proposal posted |

Once a reactive proposal is posted on the parent issue, the runner removes `needs-decomposition`, applies `needs-clarification` (blocking normal Stage 1 Tier 3 implementation claims without introducing a second blocking label), assigns the resolved human owner, and updates the Backlog `Outcome` cell under lock to `Decomposition proposed; awaiting human approval` (clearing `Owner`).

### 2. Decomposition output contract and cross-model split critique

#### Read-only execution and prompt isolation

Both `decomposition` and `decomposition_critique` execute strictly **read-only** against a clean `origin/main` checkout with read-only `gh` credentials, `copilot.sandbox: true`, `--no-custom-instructions` safety parity, and prompt overrides loaded exclusively from `origin/main` under `.fabrica/prompts/` (`decomposition.md`, `decomposition.append.md`, `decomposition_critique.md`, `decomposition_critique.append.md`) per [ADR 0003](./0003-stage-prompts-contracts-observability.md). Neither stage creates a feature branch, writes files, or mutates GitHub state.

#### Stage output schema: `decomposition`

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Add the `decomposition` stage JSON contract (`schema_version: 1`) wrapped in `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->`:

```json
{
  "schema_version": 1,
  "stage": "decomposition",
  "verdict": "proposed | already_atomic | needs_clarification",
  "summary": "Split #42 into 3 vertical slices with 1 open design decision.",
  "parent_disposition": "replace_with_children | rescope_parent",
  "parent_depends_on_local": [],
  "rationale": "Issue spans core wire schema, SQLite/Postgres adapters, and CLI commands.",
  "adr_alignment": [
    {
      "adr": "0005",
      "status": "aligned | drift_detected | amendment_needed",
      "notes": "Follows fabrica-core contract-first crate boundary."
    }
  ],
  "children": [
    {
      "local_id": "c1",
      "title": "Define wire contract and parser in fabrica-core",
      "scope_summary": "Add pure types, validation, and unit tests in fabrica-core; exclude CLI wiring.",
      "acceptance_criteria": [
        "Types and deterministic validator added in crates/fabrica-core",
        "Unit tests cover valid, malformed, and boundary inputs",
        "./tools/check passes"
      ],
      "subsystems": ["agent", "backlog"],
      "estimated_review_surface": {
        "files_changed_band": "small",
        "crates_or_dirs": ["crates/fabrica-core"],
        "risk_level": "low"
      },
      "depends_on_local": [],
      "depends_on_existing": [14],
      "requires_human_merge": false,
      "body_markdown": "## Context\n...\n## Acceptance criteria\n..."
    }
  ],
  "downstream_prerequisite_rewrites": [
    {
      "downstream_issue": 55,
      "replace_parent_with_local": ["c3"],
      "keep_parent": false,
      "rationale": "Issue #55 consumes the CLI entrypoint delivered in c3."
    }
  ],
  "open_design_decisions": [
    {
      "decision_id": "d1",
      "question": "Should decline markers invalidate on any ADR merge or only governing-subsystem ADRs?",
      "options": [
        {
          "id": "opt_a",
          "label": "Governing-subsystem ADRs only",
          "summary": "Hash only ADRs whose subsystems overlap the parent issue.",
          "tradeoffs": "Lower churn; relies on accurate ADR subsystem frontmatter."
        },
        {
          "id": "opt_b",
          "label": "Entire ADR index",
          "summary": "Hash docs/adrs/README.md.",
          "tradeoffs": "Simpler implementation; may re-trigger after unrelated ADRs."
        }
      ],
      "recommended_option_id": "opt_a",
      "affects_children": ["c1", "c2"],
      "blocking": true
    }
  ],
  "clarification_questions": []
}
```

Runner-side structural invariants (checked before critique and before any GitHub output; violations trigger [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s single bounded non-mutating repair pass):

* `parent_depends_on_local` is an optional array of child `local_id` strings. Omission or `[]` adds no blockers. A nonempty list requires `verdict: proposed` and `parent_disposition: rescope_parent`. Reject unknown IDs and keep the first occurrence of each ID in order.
* `verdict == "proposed"` requires:
  * `children.len()` in `[decomposition.min_children, decomposition.max_children]` (defaults `2..=5`; hard config ceiling `8`).
  * Every `local_id` matches `^c[1-9][0-9]*$` and is unique.
  * Every `depends_on_local` entry references an existing `local_id` in `children`. A child's `depends_on_existing` may name an issue present only as a snapshot edge target, or the parent if retained.
  * Add `parent_depends_on_local` to the retained parent's original prerequisites. Check the whole graph (children, existing issues and downstream rewrites) for cycles via three-color DFS. [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) separates sub-issue hierarchy from execution order.
  * Every child has non-empty `title`, `scope_summary`, `acceptance_criteria`, `subsystems`, and `body_markdown`.
  * Every existing Backlog row that currently lists `#<parent>` in `Prerequisite` is accounted for in `downstream_prerequisite_rewrites` (for `replace_with_children`, `keep_parent` MUST be `false` and `replace_parent_with_local` MUST be non-empty; for `rescope_parent`, either `keep_parent: true` or non-empty `replace_parent_with_local` is required).
  * Every `open_design_decisions` entry has a unique `decision_id` (`^d[1-9][0-9]*$`), at least two distinct `options`, a `recommended_option_id` matching one of its `options[].id`, and `affects_children` referencing valid `local_id`s.
* `verdict == "already_atomic"` requires `children` to be empty and `rationale` non-empty (used when `#135` or a human flags an issue that is actually cleanly scoped for one PR).
* `verdict == "needs_clarification"` requires `clarification_questions` to be non-empty (used when ambiguity is too fundamental to even draft a coherent split).

#### Independent cross-model split critique (`decomposition_critique`)

A single model drafting a decomposition often falls into predictable anti-patterns: slicing by horizontal layer ("types in PR 1, implementation in PR 2, tests in PR 3"), creating dead code that defers integration risk, missing downstream prerequisite consumers, or silently picking a contested architecture choice instead of surfacing an open design decision.

When `decomposition.require_critique: true` (default), the runner invokes a second read-only stage (`decomposition_critique`) using a **different model family** from `models.decomposition`:

* Model resolution: `models.decomposition_critique` if set, otherwise `models.review` (mirroring [ADR 0002](./0002-issue-agent-lifecycle.md)'s cross-model diversity rule). At runner startup, when `decomposition.mode != "off"` and `decomposition.require_critique == true`, the runner checks model-family diversity between effective `decomposition` and `decomposition_critique` models and logs a startup warning if they share the same family.
* The critique stage inspects the parent issue, `origin/main` codebase/ADRs, and the candidate `decomposition` JSON. Each round checks the proposed directions and subset of parent blockers. It returns `schema_version: 1`, `stage: "decomposition_critique"`:

```json
{
  "schema_version": 1,
  "stage": "decomposition_critique",
  "verdict": "approve | revise | reject",
  "summary": "Split is vertical and ADR-aligned; 1 blocking gap in c2 acceptance criteria.",
  "findings": [
    {
      "severity": "blocking | non_blocking",
      "category": "layer_only_cut | contract_boundary | adr_drift | scope_gap | dag_error | sizing | missing_decision",
      "target": "c2 | d1 | global",
      "message": "c2 implements storage without integration tests; move adapter tests from c3 into c2."
    }
  ],
  "missing_decisions": []
}
```

Critique loop behavior:

* `approve`: proceed to proposal delivery; fold any `non_blocking` findings into a collapsible `<details>` note in the rendered proposal.
* `revise`: if `round < decomposition.max_critique_rounds` (default `1`, hard ceiling `2`), re-invoke `decomposition` with the critique `findings` and `missing_decisions` injected, then re-run `decomposition_critique`. If rounds are exhausted without `approve`, do not post a flawed split for blind approval; for reactive triggers, fall back to `needs-clarification` posting the rationale and critique findings, and for `#135`, emit `decomposition.failed` (`reason_code: "critique_unconverged"`).
* `reject`: abort proposal delivery immediately and fall back cleanly (`needs-clarification` for reactive triggers; `decomposition.failed` with `reason_code: "critique_rejected"` for `#135`).

#### Hard caps on child count and recursion depth

* **Child count:** `decomposition.min_children` (default `2`, minimum `2`) and `decomposition.max_children` (default `5`, hard ceiling `8`). Splits outside `[min_children, max_children]` fail schema validation.
* **Recursion depth:** Every created child issue embeds a canonical lineage marker:

  ```html
  <!-- fabrica:lineage v=1 parent=#42 root=#42 depth=1 -->
  ```

  Root (human-filed) issues have implicit `depth = 0`. Before invoking `decomposition`, the runner parses any `fabrica:lineage` marker on the target issue. If `depth >= decomposition.max_depth` (default `1`, hard ceiling `2`), the runner emits `decomposition.skipped` (`reason_code: "max_depth_exceeded"`) and escalates directly to `needs-human` / `needs-clarification` rather than recursively fragmenting sub-issues.

### 3. Human review, decline tracking, and Backlog Issue transition

#### Proposal surface and authorized human sign-off

Agents never create child issues or rewrite Backlog rows autonomously.

* **Reactive triggers (`parent_issue_comment`):** The runner posts a single structured **Decomposition Proposal** comment on `#<parent>` containing:
  * Canonical header marker on its own line:

    ```html
    <!-- fabrica:decomposition v=1 id=dec-42-1a2b3c4d hash=9f8e7d6c5b4a trigger=stage2_too_complex state=proposed depth=1 -->
    ```

    where `id` is a deterministic proposal ID (`dec-<parent>-<8-hex>` derived from the canonical proposal payload), and `hash` is the 12-hex SHA-256 prefix of the canonicalized `DecompositionProposal` JSON.
  * For a retained parent, show the exact child IDs that add prerequisites, or `None` if the list is empty.
  * Human-readable tables: proposed child stories (`local_id`, title, subsystems, prerequisites, estimated surface), `downstream_prerequisite_rewrites`, `open_design_decisions` (options, trade-offs, recommended default), and cross-model critique summary.
  * Explicit human command footer:
    * `/fabrica approve-split <proposal_id>` (approves with all recommended defaults)
    * `/fabrica approve-split <proposal_id> d1=opt_b d2=opt_a` (approves with explicit option selections)
    * `/fabrica decline-split <proposal_id> [reason]` (declines the split)
* **Proactive trigger (`#135` `grooming_proposal_bundle`):** Returns the structured `DecompositionProposal` to `#135`'s rolling grooming approval surface. When an authorized human approves the item on `#135`'s surface, `#135` invokes the exact same `materialize_decomposition` engine with the approved `proposal_id` and any human decision overrides.

**Authorization rule:** A `/fabrica approve-split` or `/fabrica decline-split` command is honored **only** when the commenter is a non-bot user (`!login.ends_with("[bot]")`) holding repository `write`, `maintain`, or `admin` permission, verified via the GitHub collaborator permission API (identical to [ADR 0002](./0002-issue-agent-lifecycle.md) Stage 6's human merge gate). Unauthorized comments are ignored with a `warn` log. When an authorized human issues `/fabrica approve-split <proposal_id>` on a parent issue awaiting sign-off, Stage 1 Tier 1/3 detects the pending approved proposal and executes `materialize_decomposition` deterministically.

#### Persistent decline tracking

When an authorized human posts `/fabrica decline-split <proposal_id> [reason]`, the runner posts a canonical decline marker on `#<parent>`:

```html
<!-- fabrica:decomposition-declined v=1 proposal=dec-42-1a2b3c4d issue_hash=3c4d5e6f7a8b adr_hash=1b2c3d4e5f6a by=timfpark at=2026-12-12T20:00:00Z -->
```

* `issue_hash`: 12-hex SHA-256 prefix of the normalized parent issue title + body at decline time.
* `adr_hash`: 12-hex SHA-256 prefix of the sorted `(path, blob_sha)` pairs of `origin/main` ADRs whose `subsystems` intersect the parent issue's subsystems (or `docs/adrs/README.md` if the issue has no subsystems).

Before running `decomposition` for either Stage 2 `too_complex` or proactive `#135` grooming, the runner checks for the latest `fabrica:decomposition-declined` marker on `#<parent>`. If both `issue_hash` and `adr_hash` still match, the runner skips decomposition (`decomposition.skipped`, `reason_code: "previously_declined"`). A human editing the issue body, merging a new or amended governing ADR, or explicitly re-applying `needs-decomposition` supersedes the decline marker and permits a fresh proposal.

#### Idempotent child creation and parent closure

Once an authorized human approves `<proposal_id>`, `materialize_decomposition` executes deterministically (zero LLM invocations):

1. **Validate decision overrides:** Every `d<k>=<opt>` override must reference a valid `decision_id` and `option.id`. Unspecified decisions use `recommended_option_id`. If an override is malformed, post an error reply on `#<parent>` without mutating anything.
2. **Idempotent child creation:** For each child `local_id` in topological order:
   * Compute canonical idempotency key `decompose:<parent>:<proposal_id>:<local_id>` and embed both markers in the child issue footer:

     ```html
     <!-- fabrica:idempotency v=1 key=decompose:42:dec-42-1a2b3c4d:c1 -->
     <!-- fabrica:lineage v=1 parent=#42 root=#42 depth=1 -->
     ```

     (reusing [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s `fabrica:idempotency` marker convention).
   * Check for an existing issue in the repository carrying that exact `fabrica:idempotency` key before calling `gh issue create`, stripping fenced code blocks before parsing markers (matching [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)). Because the key is predictable from the public proposal comment, only reuse a matching issue if **(a)** it was authored by the runner's own GitHub App `[bot]` login (or authenticated `GH_TOKEN` agent identity) **and (b)** its parsed `fabrica:lineage` marker (also parsed after stripping fenced code blocks) has `parent=#<parent>`. If a matching issue passes both checks (for example after a mid-materialization crash), reuse its issue number rather than creating a duplicate. If any matching issue fails either check, ignore it with a warning, record a `decomposition.failed` anomaly event with `reason_code: "idempotency_marker_untrusted"` (identifying the untrusted issue in `details`), and proceed to create the legitimate child issue.
   * Create the child issue with the resolved design decisions appended under `## Decided design choices`, a human-readable `Parent: #<parent>` link, and **without** `needs-triage` (because an authorized human explicitly approved the split into the Backlog). Apply `require-human-merge` if `child.requires_human_merge` is `true`.
3. **Atomic Backlog transition:** Execute the composite `decompose` mutation under `refs/fabrica/locks/backlog` (defined below) to replace/re-scope `#<parent>` and rewrite downstream prerequisites.
4. **Parent issue finalization:** After Backlog post-write verification succeeds, post a completion comment on `#<parent>` listing all created child issues (`#<c1>..#<cN>`), recorded design decisions, and rewritten downstream rows:
   * For `replace_with_children`: remove `needs-clarification` / `needs-decomposition`, unassign any agent, and close `#<parent>` with `state_reason: "not_planned"` (explicitly annotated as superseded by `#<c1>..#<cN>`). Using `not_planned` rather than `completed` preserves [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)'s safety invariant: if any malformed or out-of-band row still referenced `#<parent>`, it will **not** falsely unblock before the replacement children actually complete.
   * For `rescope_parent`: remove `needs-clarification` / `needs-decomposition`, post the narrowed scope note, and leave `#<parent>` open in the Backlog table.

#### Shared ADR 0004 surgical Backlog mutation primitives

**Amendment to [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md):** Extend the surgical Backlog mutation vocabulary (`claim`, `outcome`, `release`, `complete`) with three composable primitives shared between Issue `#18` and `#135`, plus lock `purpose` values `decompose` and `groom`:

| Primitive              | Behavior                                                                                                                                                                    | Pre-write invariants                                                                                                                                  |
|------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------|
| `insert_row`           | Inserts one formatted row at an anchor (`before #<ref>`, `after #<ref>`, or `end_of_table`), matching the table's column count and padding extra human columns empty.       | Target `#<n>` does not already exist in the table; anchor exists (if specified); resulting prerequisite graph is acyclic (three-color DFS).           |
| `replace_row`          | Atomically replaces well-formed row `#<parent>` in-place with `1..N` ordered child rows at `#<parent>`'s exact priority position (preserving untouched rows byte-for-byte). | Row `#<parent>` exists, is well-formed, and is unowned (or owned by `@<agent>`); no child `#<c_i>` duplicates an existing row; resulting DAG acyclic. |
| `update_prerequisites` | Surgically rewrites `#<old>` -> `[#<new_1>, ...]` (or removes `#<old>`) in specified or all valid rows' `Prerequisite` cells, deduplicating refs.                           | Every target row is well-formed; resulting prerequisite graph across all valid rows is acyclic (three-color DFS); untouched cells preserved verbatim. |

For `decompose`, the runner applies `replace_row` (or `Outcome` update + `insert_row` for `rescope_parent`) and `update_prerequisites` as a **single in-memory surgical patch** written in **one** `gh issue edit` inside a single `refs/fabrica/locks/backlog` lease, subject to pre-write ownership/TTL fencing ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) Section 4).

**Semantic post-write verification predicates (extending [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) Section 5):**

| Action                  | Semantic verification predicate                                                                                                                                                                      |
|-------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `insert_row`            | Row `#<n>` exists as a well-formed row with the expected `Prerequisite` set, no duplicate issue numbers exist in the table, and the prerequisite graph is acyclic.                                   |
| `replace_row`           | For `replace_with_children`: `#<parent>` is absent and all `#<c1>..#<cN>` exist as well-formed unowned rows with expected prerequisites; zero duplicates and zero cycles.                            |
| `update_prerequisites`  | Every targeted valid row's parsed `Prerequisite` set equals the expected post-rewrite set, and the prerequisite graph is acyclic.                                                                    |
| `decompose` (composite) | Both `replace_row` (or `rescope_parent` row updates + inserted children) and `update_prerequisites` predicates hold simultaneously, and no remaining valid row still lists `#<parent>` (on replace). |

On verification failure due to a concurrent human UI edit, the runner follows [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)'s bounded retry (`locks.max_verify_retries`, default `1`): re-verify preconditions on the fresh body (aborting cleanly with `human_superseded` if `#<parent>` was already removed/reassigned or a child row was manually edited), re-apply the surgical patch, and re-verify. If retries are exhausted, post a diagnostic comment on `#<parent>` listing the already-created child issue numbers so a human can finish the table edit without losing the created issues.

### 4. Guardrails, configuration, and observability

#### Additional guardrails

* **Proposal cap per issue:** `decomposition.max_proposals_per_issue` (default `2`) counted from `fabrica:decomposition` markers on `#<parent>`. Once reached, further automated decomposition attempts emit `decomposition.skipped` (`reason_code: "max_proposals_reached"`) and escalate to `needs-human`.
* **No re-proposal while open proposal exists:** If `#<parent>` already has an unresolved `fabrica:decomposition ... state=proposed` marker without a subsequent approval, decline, or issue-body edit, skip drafting (`reason_code: "already_proposed"`).
* **Credit and timeout ceilings:** Both `decomposition` and `decomposition_critique` honor `timeouts.decomposition_seconds` (default `600`), `timeouts.decomposition_critique_seconds` (default `300`), optional `decomposition.max_credits`, and cumulative `limits.max_credits_per_issue`.
* **Traceability across telemetry:** Each child issue gets its own deterministic `issue_trace_id` per [ADR 0003](./0003-stage-prompts-contracts-observability.md), while `decomposition.materialized` records both the parent `issue_trace_id` and the list of `child_issues` so [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) timelines can correlate split ancestry without changing existing single-issue trace contracts.

#### Optional `.fabrica/config.yml` (`version: 1`) extensions

All fields are additive and optional, preserving full backward compatibility:

```yaml
# Optional extensions to .fabrica/config.yml (version: 1)
models:
  decomposition: null            # Inherits models.default when null
  decomposition_critique: null   # Inherits models.review when null (cross-model family recommended)

reasoning_effort:
  decomposition: null
  decomposition_critique: null

timeouts:
  decomposition_seconds: 600
  decomposition_critique_seconds: 300

decomposition:
  mode: off                      # off | manual | auto
  min_children: 2                # Minimum child stories per split (>= 2)
  max_children: 5                # Maximum child stories per split (hard ceiling 8)
  max_depth: 1                   # Maximum recursive split depth (hard ceiling 2)
  require_critique: true         # Run independent cross-model decomposition_critique stage
  max_critique_rounds: 1         # Bounded revision loops on critique verdict "revise" (ceiling 2)
  max_proposals_per_issue: 2     # Maximum proposals per parent issue before human escalation
  max_credits: null              # Optional credit ceiling for a single decomposition + critique run
```

#### Structured NDJSON telemetry events

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Emit the following canonical NDJSON events (inheriting the standard envelope including `telemetry_schema_version`, `event_id`, `issue_trace_id`, `agent`, and `repo`):

| Event name                         | Level  | Required event-specific fields                                                                                                                                                                                              |
|------------------------------------|--------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `decomposition.started`            | `info` | `issue_number`, `trigger_source`, `delivery_surface`, `depth`, `model`                                                                                                                                                      |
| `decomposition.critique_completed` | `info` | `issue_number`, `proposal_id`, `round`, `critique_model`, `verdict`, `blocking_findings`, `non_blocking_findings`, `duration_ms`                                                                                            |
| `decomposition.proposed`           | `info` | `issue_number`, `proposal_id`, `trigger_source`, `delivery_surface`, `child_count`, `open_decision_count`, `parent_disposition`, `duration_ms`                                                                              |
| `decomposition.approved`           | `info` | `issue_number`, `proposal_id`, `approver`, `decision_overrides`                                                                                                                                                             |
| `decomposition.declined`           | `info` | `issue_number`, `proposal_id`, `decliner`, `issue_hash`, `adr_hash`                                                                                                                                                         |
| `decomposition.materialized`       | `info` | `issue_number`, `proposal_id`, `child_issues`, `rewritten_downstream_issues`, `parent_disposition`, `duration_ms`                                                                                                           |
| `decomposition.skipped`            | `info` | `issue_number`, `trigger_source`, `reason_code` (`disabled`, `max_depth_exceeded`, `previously_declined`, `already_proposed`, `max_proposals_reached`, `already_atomic`)                                                    |
| `decomposition.failed`             | `warn` | `issue_number`, `trigger_source`, `reason_code` (`schema_invalid`, `cycle_detected`, `critique_rejected`, `critique_unconverged`, `credit_exceeded`, `timeout`, `backlog_error`, `idempotency_marker_untrusted`), `details` |

## Alternatives considered

### Autonomous child creation without human sign-off

Allowing agents to immediately create child issues and rewrite the central Backlog Issue whenever Stage 2 returns `too_complex` eliminates one human round-trip. We rejected autonomous splitting because issue decomposition encodes product scope, architectural boundaries, and open design choices; letting an agent silently fragment the Backlog risks low-quality horizontal slices, scope drift, and backlog bloat. Requiring explicit authorized-human sign-off—while automating 100% of the drafting, critique, child creation, and locked Backlog rewiring—captures the productivity gain without sacrificing human ownership of prioritization and design.

### Hardcoding decomposition directly inside Stage 2 (`readiness`)

Expanding Stage 2's JSON schema to return full child issue bodies and open design decisions whenever `verdict == "too_complex"` avoids adding a new stage. We rejected coupling decomposition to Stage 2 because: (1) Stage 2 must stay fast and cheap for the common `ready` path without loading full Backlog DAG context or deep design-decision prompts, (2) proactive Backlog Grooming (`#135`) needs to invoke decomposition on `Ready` and `Blocked` rows without running Stage 2 readiness or claiming the issue, and (3) separating `decomposition` enables an independent cross-model `decomposition_critique` stage.

### Single-model drafting without cross-model split critique

Skipping `decomposition_critique` saves one read-only Copilot CLI session per oversized issue. We rejected making single-model drafting the default because split mistakes are high-leverage: a bad decomposition spawns 3–5 flawed PRs and downstream rework, whereas a single read-only cross-model critique costs a fraction of one implementation attempt and catches horizontal layer-only cuts, ADR drift, and unstated design choices before a human even reviews the plan. Repositories that prefer lower latency can still opt out via `decomposition.require_critique: false`.

### Closing replaced parent issues as `COMPLETED`

Closing `#<parent>` with `state_reason: "completed"` upon `replace_with_children` matches how Stage 6 closes merged issues. We rejected `completed` because [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) treats `CLOSED (COMPLETED)` as a satisfied prerequisite. If a malformed Backlog row or external issue still referenced `#<parent>` and was skipped during surgical rewrite, closing `#<parent>` as `completed` would prematurely unblock dependent work before the replacement children are implemented. Closing as `not_planned` (with an explicit superseded-by-children comment) fails safe.

### Using GitHub Sub-Issues API exclusively instead of Backlog rows

Relying solely on GitHub's native Sub-Issues API to track parent-child hierarchy without updating the central Backlog Issue avoids extending [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md). We rejected native-only sub-issues because Fabrica's Stage 1 Tier 3 work selection, priority ordering, and prerequisite resolution are governed by the central Backlog Issue table. Runners may optionally link created children via GitHub Sub-Issues as a non-blocking UX enhancement in the future, while keeping the Backlog table and `fabrica:lineage` markers authoritative.

## Consequences

### Positive

* Oversized issues encountered reactively in Stage 2, flagged manually via `needs-decomposition`, or detected proactively by `#135` share one audited, trigger-agnostic decomposition contract, cross-model critique loop, and deterministic materialization engine.
* Cross-model split critique and explicit `open_design_decisions` catch horizontal layer-only splits, ADR drift, and hidden architectural choices before child issues are ever created.
* Shared [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) surgical primitives (`insert_row`, `replace_row`, `update_prerequisites`) and idempotent child creation (`fabrica:idempotency`) guarantee crash-safe, duplicate-free, cycle-free Backlog transitions with byte-for-byte preservation of untouched rows.
* Hash-pinned decline markers (`fabrica:decomposition-declined`) and hard depth/count/proposal caps prevent nagging loops and runaway recursive backlog fragmentation.
* Defaulting `decomposition.mode: off` keeps rollout strictly opt-in and zero-risk for existing adopters.

### Trade-offs and follow-up work

* Adding `decomposition` and `decomposition_critique` introduces two read-only Copilot CLI calls when triggered; hard caps (`max_critique_rounds: 1`, `max_proposals_per_issue: 2`, optional `decomposition.max_credits`) bound token spend.
* Human sign-off via `/fabrica approve-split` introduces one asynchronous review turn before child issues enter the Backlog, trading autonomous speed for scope and architectural governance.
* Reactive approval detection requires Stage 1 polling to inspect open `needs-clarification` Backlog rows that carry an active `fabrica:decomposition ... state=proposed` marker (bounded via conditional `ETag` polling per `fabrica-github`).

## Follow-up decisions

Subsequent ADRs and implementation stories build directly on this contract:

* **Implementation story — shared ADR 0004 surgical Backlog primitives:** Implement `insert_row`, `replace_row`, `update_prerequisites`, composite `decompose` mutation, three-color DFS pre-write cycle check, and semantic post-write verification in `fabrica-core` and `fabrica-github`.
* **Implementation story — decomposition stages and materializer:** Add `decomposition` and `decomposition_critique` prompt templates, JSON schemas, comment/decline/lineage marker parsers, authorized-human command handling, and deterministic `materialize_decomposition` in `fabrica-core` and `fabrica-agent`.
* **Backlog Grooming topology (`#135`):** Start with [ADR 0028](./0028-composable-workflow-topologies.md)'s read-only preview of `DecompositionRequest` -> `DecompositionProposal`. The preview neither claims nor publishes. A grooming approval surface and materialization require a separate decision.
* **Optional GitHub Sub-Issues linkage:** Future UX enhancement to mirror `fabrica:lineage` parent-child links into GitHub's native Sub-Issues graph after child creation without altering Backlog table authority.
