---
title: ADR authoring checklist
description: Required design, provenance, safety, and maintenance checks for Fabrica architecture decisions
ms.date: 2026-12-16
ms.topic: reference
---

## Before proposing a decision

Apply this checklist when writing, amending, or reviewing an ADR. It lives
under the same human review gate as the [documentation guide](../../docs/AGENTS.md)
but is not an automatically loaded `*.instructions.md` file.

* **Check what shipped.** Inspect `crates/` and `webapp/` on `main` before
  proposing compatibility aliases, desugaring, or abstractions over earlier
  decisions. Do not design shims for schemas that were never implemented.
* **Prefer native GitHub and Actions features** over duplicating execution,
  ordering, or orchestration in the outer runner.
* **Backlog selection:** For departures from human priority, review
  eligibility, the shared queue-age limit, claim rollback and the
  merge-rate comparison against [ADR 0035](../../docs/adrs/0035-subsystem-aware-backlog-selection.md).
  Require human sign-off before changing that boundary.
* **Keep `Accepted` decisions immediately usable.** Every accepted follow-up
  becomes backlog work. Defer speculative extensions explicitly and avoid
  dependencies on unsettled decisions. Use `Proposed` for exploratory designs.
* **Check existing contracts.** Read the exact bounds, timeouts, and closed
  enum variants of every reused lock, schema, or protocol. If the design
  relaxes or extends them, amend the governing records in both directions.

## Specify how the design works

* **Independent hosts:** When Stage 4 or another peer verifies declarations
  from the author runner, specify how they travel via PR-author-owned GitHub
  state. Run anti-weakening baselines from a checkout of `effective_base_sha`,
  not the PR branch. Do not assume the peer can read the author's disk.
* **Budgets and failures:** Measure representative default-branch diffs or
  payloads before setting byte, rate, or interval defaults. Specify chunking
  or truncation on overflow and what happens on failure. Automated triggers
  must record attempt timestamps and enforce cooldowns on every failure path.
* **Confidential workflows:** For security or other confidential work, audit
  console and CI logs, public Git refs, tracked config and ignore files, and
  hashes over enumerable inputs. Public metadata must not reveal unfixed findings.
* **GitHub markers:** Apply the [marker requirements](../../docs/AGENTS.md#github-html-comment-markers)
  to both design and implementation. Specify stripping, actor and scope
  verification, and fail-closed handling for each marker.

## Publish and maintain the record

1. **Only for a new numbered record**, before picking a number run
   `cargo run --quiet --locked -p fabrica-runner -- adr-number` from this checkout.
   Supply `--pr NUMBER` for an existing PR. This checks the live default branch
   and open proposals, not just the local index. If discovery fails, stop and
   report the diagnostic; do not guess. Use `NNNN-slug.md` in `docs/adrs/`. Start with
   `## Decision summary`. Explain the decision, alternatives, and trade-offs.
   Mirror frontmatter `subsystems` in the `Subsystems` column of the
   [ADR index](../../docs/adrs/README.md).
2. On the new `Status` line, list `amends [ADR NNNN](./NNNN-slug.md)` with
   a brief scope note for each amendment. On **each** older record's `Status`
   line add `amended YYYY-MM-DD by [ADR NNNN](./NNNN-slug.md)` linking back.
3. During conflict resolution run the same command with `--check --pr NUMBER`
   against the original PR head. Merged records win, then the lowest open PR
   number, then unpublished work. Keep a free or winning number on retries.
   In an authorized writer stage only, move the losing proposal to the
   reported number, keeping its slug. Update its title, frontmatter, index row,
   both directions of all `Status` links, other affected references and PR
   title and summary together. Compare each reference with the proposal diff
   and link destination. Never replace numbers globally, drop the winning record
   or change unrelated history. Escalate unclear references or conflicting
   evidence. Respect holds and reserved paths. Managed writers return
   `pr_title` and `pr_summary_bullets` to the runner, never edit GitHub.
4. Run `./tools/check` before committing. Review the links and scope as well:
   structural checks alone cannot verify that an amendment covers every change.
   For new records rerun `adr-number --check` on the committed head just before
   publication or returning to the runner. See [recovery](../../docs/operations.md#adr-number-collisions).
