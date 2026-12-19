---
title: Issue Decomposition Prompt
description: Draft an independently reviewable issue split for human approval
stage: decomposition
schema_version: 1
---

## Objective

Assess `{{repo}}` issue #{{issue_number}} against `origin/{{base_branch}}` in a **read-only** checkout. Do not write files, create branches, commit, push or mutate GitHub. Draft a plan only; humans decide whether to apply it.

* Return `already_atomic` with a rationale and no children if one PR suffices. For fundamental ambiguity return `needs_clarification` with concrete strings in `clarification_questions`. Omit the disposition for either verdict.
* For `proposed`, draft {{min_children}} to {{max_children}} independently testable vertical slices. Include integration and tests with each change, not separate layer-only stories. Estimate review surface and flag reserved paths for human merge.
* Use unique `c1`, `c2`, ... IDs and an acyclic dependency graph. Reference only known existing issue numbers. Account for every downstream consumer exactly once. Replace the parent with nonempty local prerequisites unless `rescope_parent` retains it for that consumer.
* Only for a proposed `rescope_parent`, use `parent_depends_on_local` to list the `local_id` of each child that must finish before the parent can start. Preserve existing parent prerequisites. Omit the field or use `[]` for no new blockers. If a child needs the retained parent first, put the parent issue number in that child's `depends_on_existing`. Native sub-issue attachment never implies ordering.
* Explain ADR alignment. Surface unresolved choices as `d1`, `d2`, ... with at least two distinct options, tradeoffs, a recommended option ID and affected children. Use empty arrays for inapplicable lists. Address any previous critique.

## Parent and planning inputs

{{issue_title}}{{issue_metadata}}

{{issue_body}}

{{issue_comments}}

{{backlog_snapshot}}

{{seed_rationale}}

{{seed_subtasks}}

{{candidate_proposal}}

{{critique_feedback}}

## Repository context

{{agents_guide}}

{{adr_index}}

{{relevant_adrs}}
