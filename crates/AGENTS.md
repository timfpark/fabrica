---
title: Crates Agent Guide
description: Operating conventions for Rust workspace crates in the Fabrica crates directory
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - agents
  - crates
  - rust
  - workspace
  - conventions
estimated_reading_time: 1
---

## Crate documentation and architecture

* Read and maintain each crate's `crates/<crate>/README.md` as the single source of truth for that crate's responsibility, public modules, and capabilities rather than duplicating module lists in root [AGENTS.md](../AGENTS.md).
* Follow [rust.instructions.md](../.github/instructions/rust.instructions.md) for the four-kind crate dependency matrix (`Kit`, `Contract`, `Implementation`, `Binary`), shared workspace lints (`[lints] workspace = true`, `unsafe_code = "forbid"`), and testing boundaries.
* See [Cargo.toml](../Cargo.toml) for the authoritative workspace member list and [docs/development.md](../docs/development.md) for contributor setup and workspace layout.

## Validation and reserved paths

Follow the root [execution mode](../AGENTS.md#execution-mode). The validation commands below apply to interactive development and managed implementation or repair, not read-only stages. Stage 4 reviews are static.

* During iteration, run focused crate tests with `cargo test -p <crate>`. See [Common change recipes](../docs/development.md#common-change-recipes) for cross-cutting handoffs and focused checks.
* Before committing, run `./tools/check` from the repository root (enforces `cargo fmt --check`, `cargo build --locked`, `cargo clippy --locked -D warnings`, `cargo test --locked`, and Markdown checks).
* **Reserved paths:** `crates/fabrica-core/prompts/**` is listed in `merge.require_human_paths` ([.fabrica/config.yml](../.fabrica/config.yml)); PRs modifying prompt templates stop at the Stage 6 human merge gate (`needs-human`). Avoid incidental edits to prompt templates on unrelated PRs.
* Avoid creating per-crate `AGENTS.md` files unless a crate develops sharp, non-obvious footguns; keeping `**/AGENTS.md` surfaces minimal prevents routine crate PRs from triggering the human merge gate.
