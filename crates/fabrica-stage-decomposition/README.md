---
title: fabrica-stage-decomposition
description: Read-only single-issue split planning, independent critique and bounded revision for Fabrica workflows.
---

## Responsibility

This Implementation library depends only on `fabrica-core` within the workspace.
[`SplitPlanner`](src/lib.rs) implements the [ADR 0028](../../docs/adrs/0028-composable-workflow-topologies.md)
pilot, not a separate workflow or a crate per lifecycle stage.

The [contract](../fabrica-core/src/decomposition.rs) pairs `DecompositionPlanner::plan`
with a trusted `PlanningSnapshot`, a `PlanningExecution` port and the caller's
issue credit budget. The planner redacts and validates each draft against the
prerequisite graph before hashing it. With critique enabled, only approval of
the current candidate returns a proposal. Rejection, exhausted revisions,
unavailable credit for another call and cancellation return typed stops.

[`fabrica-runner`](../fabrica-runner/src/main.rs) injects one provider.
The [attempt adapter](../fabrica-agent/src/runner/planning.rs) runs only draft
and critique calls on the same detached checkout. [Delivery](../fabrica-agent/src/runner/decomposition.rs)
owns eligibility, evidence checks, cleanup, publication, human approval and release.
The planner cannot claim issues, write to GitHub or apply proposals.

## Tests

* [Planner with execution doubles](src/tests.rs): `cargo test --locked -p fabrica-stage-decomposition`
* [Delivery with a planner double](../fabrica-agent/src/runner/tests/decomposition.rs): `cargo test --locked -p fabrica-agent runner::tests::decomposition`
* [Composed runner with real Git and synthetic Copilot replies](../fabrica-runner/tests/agent_mvp.rs): `cargo test --locked -p fabrica-runner --test agent_mvp decomposition`
