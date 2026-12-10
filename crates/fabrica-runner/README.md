---
title: fabrica-runner
description: Binary crate providing the fabrica CLI entrypoint, configuration composition, and startup diagnostics
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - rust
  - binary
  - cli
  - fabrica-runner
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Binary (binary only — exposes no library target)
* **Workspace dependencies:** `fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`

`fabrica-runner` builds the `fabrica` executable and owns CLI argument parsing, environment/config composition, and startup health diagnostics:

* `fabrica doctor`: Validates tool versions (`git`, `gh`, `copilot`), `copilot --help` flags, decoupled auth and `settings.json`, read-only GitHub credentials, `.fabrica/config.yml` precedence and `runner.min_version`, cross-model diversity, target repository, and central Backlog Issue discovery without exposing secrets.
* `fabrica render-prompt`: Dry-run renders and validates stage prompt templates with `origin/main` `.fabrica/prompts/` overrides and Stage 4 `scoped_guides`.
* `fabrica run`: Runs startup preflight checks, validates worktree placement, composes observability/credential/Copilot harness adapters, emits `runner.started`, and prepares the outer Issue Agent loop.
* `fabrica init`: Placeholder CLI entrypoint aligned with `tools/setup`.
* `fabrica version`: Prints SemVer, commit SHA, target triple, and supported schema versions.
