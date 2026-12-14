---
title: Documentation Agent Guide
description: Directory map and operating conventions for architecture records and reference materials in docs
author: Tim Park
ms.date: 2026-12-13
ms.topic: reference
keywords:
  - agents
  - documentation
  - adrs
  - previous work
  - conventions
estimated_reading_time: 3
---

## Documentation map

| Path                                        | Contents                                                                                                  | When to read                                                                           |
|---------------------------------------------|-----------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------|
| [adrs/](./adrs/README.md)                   | Architecture Decision Records and index capturing accepted design choices and governed subsystems         | Before modifying governed subsystems or proposing new architectural changes            |
| [cli.md](./cli.md)                          | Canonical `fabrica` CLI reference covering subcommands, precedence, environment overrides, and exit codes | When invoking `fabrica` subcommands, configuring env overrides, or checking exit codes |
| [development.md](./development.md)          | Contributor setup, Dev Container environment, Cargo workspace crate map, and validation workflow          | When contributing to Fabrica itself or setting up a local development environment      |
| [operations.md](./operations.md)            | Multi-agent pool sizing, `fabrica init`, read-only App onboarding, container egress, and E2E runbook      | When deploying or operating an Issue Agent pool against a repository                   |
| [previous-work/](./previous-work/README.md) | Prior art and production case studies on autonomous coding agents and AI software factories               | When researching orchestration patterns, safety boundaries, review gates, or metrics   |

## Operating conventions

### ADR authoring and maintenance

* Read the `Decision summary` of applicable ADRs in [docs/adrs/README.md](./adrs/README.md) before changing governed subsystems.
* Record consequential architectural choices in a new numbered ADR under `docs/adrs/` starting with a `Decision summary` section and declaring governed `subsystems` in YAML frontmatter (mirrored in the `Subsystems` column of [docs/adrs/README.md](./adrs/README.md)).
* Cross-link ADR amendments bidirectionally on `Status` lines: the new ADR's `Status` line must list `amends [ADR NNNN](./NNNN-slug.md)` (with a brief scope note), and every amended ADR's `Status` line must add `amended YYYY-MM-DD by [ADR NNNN](./NNNN-slug.md)` so readers starting from an older record can trace active amendments.
* **Ground designs in implemented code on `main`:** Inspect `crates/` and `webapp/` before proposing compatibility aliases, desugaring, or abstractions over earlier ADRs; do not invent shims for unimplemented schemas.
* **Maximize native GitHub and GitHub Actions capabilities:** Prefer native platform and CI mechanisms over duplicating execution, ordering, or orchestration frameworks in the outer runner.
* **Scope `Accepted` ADRs to the minimal immediately-consumable slice:** Explicitly defer speculative extensions and avoid coupling to unsettled open ADRs (or use `Status: Proposed` for broader exploratory designs), since every `Accepted` follow-up becomes a Backlog work item.
* **Specify cross-host transport and base-commit provenance for peer-stage invariants:** Whenever Stage 4 (or another independent peer host) validates author-runner declarations or anti-weakening baselines, explicitly define how declarations travel via PR-author-owned GitHub state and ensure base baselines execute from the `effective_base_sha` checkout rather than the PR branch.
* **Check reused ADR numeric limits and closed enums:** Before reusing an existing ADR's lock, schema, or protocol, inspect its exact bounds, timeouts, and enum variants and add a bidirectional amendment whenever the new workflow requires relaxing or extending them.
* **Ground byte, rate, and interval budgets in real repository measurements and specify overflow/failure behavior:** Measure representative default-branch diffs or payloads before choosing defaults, define explicit chunking or truncation rules for overflow, and ensure every automated trigger records attempt timestamps and applies cooldowns across all failure modes.
* **Eliminate public-repository metadata side channels:** For any confidential or security workflow, audit console/CI logs, public Git refs, tracked config/ignore files, and hashes over enumerable inputs so unfixed findings cannot be inferred publicly.
* **Renumber ADRs atomically on merge conflict:** When renumbering an ADR after a concurrent merge to the default branch, update all five surfaces together—filename, frontmatter `title`, [docs/adrs/README.md](./adrs/README.md) row, every bidirectional `Status` amendment link on amended ADRs, and the PR title.

### GitHub HTML comment markers

* Any new ADR or implementation that parses `<!-- fabrica:* -->` markers from GitHub issues, pull requests, or comments must follow [ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md) and explicitly specify:
  * **Markdown and fenced code block stripping** before parsing markers (stripping fenced code blocks, indented code blocks, blockquotes, and multi-line HTML comments so quoted examples cannot trigger state transitions).
  * **Explicit authorship and permission verification** matching the marker's trust tier (e.g., trusted runner bot/agent identity plus entity/lineage scope for `fabrica:idempotency` reuse; non-bot repository `write`/`maintain`/`admin` permission for human approval/command markers).
  * **Fail-closed anomaly handling** (ignoring untrusted, malformed, or out-of-scope markers with a warning and structured `marker.rejected` telemetry reason code rather than silently trusting them).

### Reference documentation and validation

* Keep [docs/previous-work/README.md](./previous-work/README.md) up to date whenever reference documents are added, renamed, or removed in `docs/previous-work/`.
* Treat materials in `docs/previous-work/` as background context rather than binding repository rules; active design decisions live in `docs/adrs/`.
* Respect confidentiality notices on internal reference documents and do not publish restricted content externally.
* Include required YAML frontmatter (`title`, `description`) and validate documentation edits with `./tools/check` before committing.
