---
title: "ADR 0028: Composable Workflow Topologies"
description: Separate reusable stage capabilities from typed Rust workflow transitions and bounded execution, starting with read-only decomposition planning.
ms.date: 2026-12-17
ms.topic: concept
subsystems:
  - agent
  - config
  - observability
  - backlog
---

## Decision summary

* Status: Accepted (2026-12-17); amends [ADR 0011](./0011-automated-issue-decomposition.md) (read-only first grooming consumer), amends [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (defer shared workflow registry), and amends [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (built-in descriptor integration, not repository registration); amended 2026-12-18 by [ADR 0031](./0031-backlog-grooming.md) (grooming preview and subsequent opt-in writer).
* Subsystems: `agent`, `config`, `observability`, `backlog`
* **A stage owns a capability, a topology owns the transitions, and the runtime enforces execution guarantees.** Compose audited Rust code. Configuration selects supported behavior and limits, never edges or authority.
* Extract the single-issue planner from delivery. Prove reuse with a no-claim, read-only grooming preview before generalizing. This decision adds no executable workflow, configuration key, event or default behavior.

## Context

At `1ea52ef`, [IssueAgentRunner](../../crates/fabrica-agent/src/runner.rs)
selects work, dispatches [ADR 0002](./0002-issue-agent-lifecycle.md) delivery
and handles stage attempts. [Split planning](../../crates/fabrica-agent/src/runner/decomposition.rs)
already serves Stage 2 and a manual label, but lives on the same runner as
proposal publication and backlog release. Reusing that method for a preview
would give a reader access to a writer. Two triggers are not two workflows.

The [stage types](../../crates/fabrica-core/src/stage.rs) distinguish seven
closed `Stage` variants from `ReasoningStage`, which also covers decomposition
and critique. Open telemetry IDs (#127), [two built-in descriptors](../../crates/fabrica-core/src/topology.rs)
and a [workflow label in the UI](../../webapp/src/pages/issues/IssueDetailPage.tsx)
do not imply two dispatchers. #128 specifies `security_review`; neither its
Tier 4 selector nor its watermark store runs here. Likewise, `ProactiveGrooming`
is a [request variant](../../crates/fabrica-core/src/decomposition.rs), not a
grooming loop. Use those designs to test the boundary, not as production
evidence for a general engine.

## Decisions

### Compose by calling capabilities, not by interpreting a graph

The catalog is the set of built-ins the binary wires and Rust can dispatch
exhaustively. Today that is `feature_delivery`. Adding a topology requires a
reviewed selector, transition code, recovery rules, tests and a read-side
description. There is no dynamic registry, `.fabrica/workflows/` interpreter
or lookup of executable code by telemetry ID.

* **Source:** Return an eligible candidate with its repository, unit identity and evidence. A queue row, PR, timer or alert is a reason to look, not a claim. Recheck live eligibility under the applicable ownership protocol before acting.
* **Stage:** Accept typed inputs and only the ports needed for one capability. Return a domain result or typed failure, never a successor, shell command to dispatch or grant of permission. A capability can be deterministic Rust or use several bounded reasoning calls. Keep its local invariants, validation and focused tests together.
* **Topology:** Match results against trusted policy and current state. Choose to advance, wait and resume, retry within a named bound, hand off, escalate or finish. Specify who can resume and what evidence they need at each exit. For example, CI classification reports a failure; delivery decides whether it warrants repair, has attempts left and still owns the head. A wait, gate or milestone need not be a stage or crate.
* **Runtime:** Execute the requested attempt under a fixed workspace mode, deadline, cancellation signal and remaining budget. Measure elapsed time and usage even on failure. Own child, credential, worktree and reservation lifetimes. Return the outcome; do not infer retry safety, select work or publish domain changes.

Keep semantic retries with the owner of the operation. A planner may revise a
draft; only delivery may reopen CI convergence. The runtime enforces the
supplied bounds across calls, including backoff and repair. Preserve the
existing stage attempt policy: at most three transient retries (2, 4, 8 second
backoffs), one timeout retry for read-only stages only, and the harness's
single non-mutating schema repair. Do not wrap these in another retry loop.
Cancellation interrupts backoff, stops new attempts and joins children before
cleanup. Discard late output; reconcile any uncertain write before retrying.

### Keep authority outside the model

Apply [ADR 0003](./0003-stage-prompts-contracts-observability.md) at the
execution boundary, not by asking each prompt to follow policy:

1. Compile transitions into the trusted runner. Load repository configuration, prompt overrides and scoped instructions only from `origin/<default>` (`origin/main` here), never the candidate branch. Preserve explicit operator overrides. Pin policy and input SHAs; revalidate before publication. Invalid or stale authority cannot authorize a write.
2. Use fresh sandboxed sessions, untrusted-data framing and `--no-custom-instructions` on untrusted checkouts. Derive `ReadOnly` or `ReadWrite` from the stage type. Enforce post-run Git invariants. Even writers can only edit and commit locally; expose separate short-lived read-only `gh` access, never runner credentials.
3. Preserve immutable safety and output envelopes, stage identity, `schema_version: 1` and domain validation. Truncate only optional context within existing budgets; missing required evidence, invalid output after repair or exhausted limits stop the action. Enforce distinct model families for implementation and review and for required independent critique.
4. Deterministic writers alone perform GitHub mutations. Retain local checks, external CI evidence, independent head-pinned review and reserved-path human merge gates. For cross-host verification the author publishes declarations and evidence in PR-owned GitHub state, not a local file. Recompute `effective_base_sha` as the merge base of the trusted default ref and exact head. Run anti-weakening baselines from that base checkout, never the PR tree. Peers verify the pair read-only; stale evidence cannot pass ([ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)).

Reuse [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)
without new markers. Strip fenced and indented code, blockquotes and multiline
HTML comments with the shared parser. Check trusted runner identity, surface,
entity, hash and lineage for state and idempotency. Human commands require a
non-bot, non-agent user with live `write`, `maintain` or `admin` permission.
Ignore invalid or out-of-scope markers with a redacted `marker.rejected`
warning and reason code. Accept structural delimiters only in the authoritative
Backlog Issue body; invalid delimiters there are a schema error.

### Admit one foreground unit and recover from external state

Keep Stage 1 ordering: actionable owned work, eligible peer review, then
eligible backlog claims under existing per-agent and repository CONWIP limits.
An optional periodic workflow gets idle capacity only after all three tiers
are known clear. A failed queue read is not idle. Admit at most one bounded
unit, then reconsider delivery from the top. No batching past newly eligible
reviews. This bounds delay to the in-flight unit, not guaranteed periodic
progress under constant delivery load. For a required cadence prefer a
dedicated identity and scheduled GitHub Actions invocation once supported,
subject to the same admission, single-flight and spending rules.

Preserve [ADR 0026](./0026-concurrent-agent-execution-and-deterministic-reconciliation.md):
one foreground cycle, at most one AI session, no recursive polling. A wait
does not release an active reservation. Reserve the issue and canonical
`(repo, PR number)` across head changes through read-back. Only the bounded
author path may observe and promote unrelated drafts in the background;
never use it for another topology. Keep shutdown and lease/claim renewal
independent of slow work. Fence writes on uncertain ownership, drain active
operations and release only owned resources.

The topology owns durable progress, not an in-memory program counter:

* **Delivery:** Reconstruct from GitHub ownership, issue/PR state, exact head, reviews, checks and trusted attempt history. Respect `max_review_rounds`, `max_ci_fix_attempts` and `max_sync_attempts` (defaults 3, 2 and 3). On exhaustion hand off to a human, not another workflow with a fresh counter. After an ambiguous response read back and perform only missing idempotent steps. Keep [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) locking, preconditions and verification inside the backlog writer, never across AI work.
* **Periodic work (design constraint, not a new scheduler):** Under the workflow's own single-flight lease, recheck due time or commit delta and persist `last_attempt_at` before costly work. Enforce cooldown on every automated failure, including preflight, cancellation and timeout. If persistence fails, do not run; back off rather than spin. Advance the completion watermark only through fully processed chunks. ADR 0015 owns its neutral Git-ref cursor and optional [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) ledger equivalent. Passive telemetry, baseline alerts and wakeups are never leases or checkpoints.

For example, after publishing a fix the author returns to selection while
CI runs. On restart the author reloads the PR and current head, not the last
local stage result. Pending or incomplete checks mean wait. A new head
invalidates old CI evidence, not the PR's attempt history. A green head can
return to peer review; it is not permission to merge.

Confidential workflows retain their own disclosure policy. Keep finding
details, counts and hashes over enumerable inputs out of public refs, tracked
config and ignore files, console, CI logs and public reports. Failure to reach
an authorized private destination cannot fall back to public filing.

### Pilot: one planner, two callers

Separate `draft_split` from trigger selection, ownership, rendering for a
destination and materialization. Give the planner a `DecompositionRequest`,
pinned issue and ADR context, prerequisite snapshot and bounded read-only
execution. It needs neither the whole runner nor a GitHub write port.
Validate child bounds and the prerequisite graph. Return `already_atomic`,
`needs_clarification`, a validated proposal with its input fingerprints, or
a typed stop. With critique enabled (default), `approve` accepts the plan,
`reject` stops and `revise` permits at most `max_critique_rounds` revisions
(default 1, maximum 2). Exhaustion is not approval.

Use the existing 600-second draft and 300-second critique defaults. Charge
attempts, repairs and revisions to the same applicable budget; use the lesser
remaining allowance when both `limits.max_credits_per_issue` and
`decomposition.max_credits` are set. Neither cap is set by default. Do not
start more planning when a required allowance is unknown or exhausted.

* **Delivery:** `auto` can seed planning from Stage 2 `too_complex`; `manual` or `auto` accepts an authorized `needs-decomposition` label. Check decline history, lineage and proposal limits. Recheck ownership and unchanged inputs before posting to `parent_issue_comment` and handing off to a human. Only a separate authorized approval permits deterministic child creation and backlog edits. Clarification or failure follows the existing delivery handoff.
* **Grooming preview (conditional on #135):** Inspect one eligible snapshot with `proactive_grooming` and `grooming_proposal_bundle`. Respect opt-outs, declines and the same planning limits. Return the proposal, skip or diagnostic to the preview caller only. Discard stale results. No issue claim, label, comment, approval, child, backlog edit or automatic fallback to delivery, even on failure.

### Place code and preserve compatibility

Follow [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md).
Keep pure DTOs, validation, results and narrow ports in `fabrica-core`.
Keep delivery transitions and initially private capability modules in
`fabrica-agent`. The [Copilot harness](../../crates/fabrica-copilot/src/harness.rs)
implements session mechanics behind the execution boundary, not scheduling.
Extract a cohesive Implementation only for independent use; inject its
execution port and supply the planner to callers from
[fabrica-runner](../../crates/fabrica-runner/src/main.rs). No sibling
Implementation dependencies, including tests. Keep decisions out of binary wiring.

Existing `.fabrica/config.yml` `version: 1` files need no migration.
Preserve CLI over environment over file over defaults, including
`decomposition.mode: off`. Future choices require typed validation and
explicit opt-in. No aliases for unshipped configuration.

Preserve `telemetry_schema_version: 1`, event names, timings, `run_id`,
issue traces and SHA correlation. Missing `workflow` means `feature_delivery`.
Attribute shared stages to the calling workflow, not a new workflow per call;
do not invent a delivery claim for a preview. Keep `WorkflowId` and `StageId`
open for reporting only. Supply ADR 0017 `TopologyDescriptor` values through
the pure built-in catalog. Test nodes, edges and loop attribution against
actual traces. Neither `built_in` nor `observed_fallback` grants dispatch.

## Alternatives considered

* **Keep extending delivery.** Cheapest for one trigger, but every new caller inherits delivery's ownership assumptions and tests. A preview should not need a fake claim or a switch that suppresses writes.
* **Declarative graph or constrained composition of audited nodes.** Easier to customize without a release. Even safe nodes can be ordered to bypass approval, reset a retry bound or publish stale evidence. Proving all paths safe would require a second policy language and migration protocol.
* **Generic Rust engine and one crate per node.** Static types help, but a common checkpoint, retry and lease API would encode unproven similarities. Direct calls keep the capability reviewable at the cost of a release for new transitions.

## Consequences

A capability change can be reviewed from its contract, implementation and
focused tests. Topology tests own transition coverage; runtime tests own
cancellation, resource cleanup and budget enforcement. Some selection and
recovery code stays specific to each workflow. That duplication is preferable
to sharing authority or promising fair scheduling without operational evidence.

## Follow-up decisions

1. Isolate planning (#1041), establish the delivery boundary (#1042), share bounded execution (#1043), then extract and inject the planner (#1044). Preserve delivery outcomes and existing event traces at each step.
2. After the grooming decision (#135), add the preview (#1045). In #1046 use contract doubles and binary composition tests to drive identical snapshots through both callers. Compare plans, critique limits, cancellation and reporting; prove zero preview writes on success, stale input and failure. Do not widen the abstraction without this evidence.
3. Migrate CI convergence (#1047), then selection and dispatch (#1048) incrementally. Keep test-only #680, #681 and #682 separate.

The planner addresses #18, not general design councils (#20). Keep #21's
[ADR 0014](./0014-pluggable-verification-gates-and-multimodal-ui-review.md)
CI capture and read-only review boundary; no generic gate runner. Post-merge
soak (#22) and production-signal synthesis (#100) still need their own evidence,
authority and escalation decisions. Validate periodic scheduling and recovery
against a running #128 before sharing them with documentation gardening
(#136). None of these roadmap items enables a trigger or grants write access here.
