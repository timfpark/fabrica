---
title: Documentation Agent Guide
description: Documentation map, required ADR practices, and reference handling in Fabrica
author: Tim Park
ms.date: 2026-12-16
ms.topic: reference
---

## Documentation map

* [Architecture decisions](./adrs/README.md): accepted designs and governed subsystems.
* [CLI reference](./cli.md): canonical subcommands, configuration precedence, environment overrides and exit codes. Link here instead of duplicating flag lists.
* [Development](./development.md): contributor and dev container setup, crate map and validation workflow. See [Common change recipes](./development.md#common-change-recipes) for cross-cutting handoffs and focused checks.
* [Operations](./operations.md): repository onboarding, pool sizing, read-only App setup, container egress and end-to-end runbook.
* [Insights](./insights.md): historical context on Fabrica's first week of self-development, not current policy or performance targets.
* [Previous work](./previous-work/README.md): background research and case studies, not binding rules.

## ADR authoring and maintenance

Read the `Decision summary` of each applicable record before changing a governed subsystem. For any ADR proposal, amendment or review, follow the mandatory [ADR authoring checklist](../.github/instructions/adr-authoring.md). In Stage 4 use the trusted default-branch version, not the PR's copy.

* Record consequential decisions in a new numbered `docs/adrs/NNNN-slug.md` starting with `## Decision summary`. Mirror YAML `subsystems` in the [index](./adrs/README.md) row.
* Cross-link every amendment on both `Status` lines: `amends` with scope on the new record and `amended YYYY-MM-DD by` on each older one. Check prior bounds, timeouts and enums before reuse. Renumber all references and the PR title together after a number conflict.
* Ground proposals in implemented `main` behavior, prefer native GitHub and Actions capabilities, and limit `Accepted` scope to immediately usable work. Defer speculative extensions.
* Specify cross-host transport and `effective_base_sha` provenance for peer verification. Measure budgets, define overflow and failure handling, and check public metadata for confidential disclosures.

## GitHub HTML comment markers

Every ADR or implementation parsing `<!-- fabrica:* -->` in GitHub issues, PRs or comments must follow [ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md). Explicitly specify:

* **Markdown stripping:** Use the shared parser to exclude fenced and indented code, blockquotes and multi-line HTML comments before extraction.
* **Authorship, permissions and scope:** Check the marker's trust tier, including trusted runner identity and entity/lineage for idempotency, non-bot non-agent users with live `write`/`maintain`/`admin` permission for human commands and approvals, and the authoritative Backlog Issue body for delimiters.
* **Fail closed:** Ignore malformed, untrusted or out-of-scope markers with a warning and structured `marker.rejected` reason code. Invalid authoritative backlog delimiters are a schema error.

## Reference documentation and validation

* Update the [previous-work index](./previous-work/README.md) when adding, renaming or removing references there. Respect confidentiality notices; never publish restricted content externally.
* Include YAML `title` and `description` and run `./tools/check` before committing. Keep binding agent rules under the [human merge gate](../AGENTS.md#reserved-paths-and-human-merge-gates).
