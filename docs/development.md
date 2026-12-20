---
title: Fabrica Development Guide
description: Contributor setup, Dev Container environment, Cargo workspace crate architecture, and validation workflow for developing Fabrica
author: Tim Park
ms.date: 2026-12-17
ms.topic: how-to
keywords:
  - development
  - devcontainer
  - cargo workspace
  - contributing
  - validation
estimated_reading_time: 6
---

## Repository and crate layout

| Path                                                                        | Purpose                                                                                                                                                                                                                                                                        |
|-----------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| [Cargo.toml](../Cargo.toml)                                                 | Unified 12-crate Rust Cargo workspace. The rows below list each member and its responsibility.                                                                                                                                                                                 |
| [crates/fabrica-core/](../crates/fabrica-core/)                             | **Contract** crate (lib): pure, I/O-free config loader, domain types, prompt templates/renderer, output schemas, attempt markers, redactor, telemetry, pool, and agent/Copilot contracts                                                                                       |
| [crates/fabrica-git/](../crates/fabrica-git/)                               | **Implementation** crate (lib): Git worktree lifecycle, per-agent namespacing and stale worktree reaping, `origin/main` reads, post-exit invariant verifier, RAII cleanup guards                                                                                               |
| [crates/fabrica-github/](../crates/fabrica-github/)                         | **Implementation** crate (lib): deterministic `gh` CLI wrapper (`ETag`/backoff/`Date`), per-agent and read-only App token minting, `init`/`pool` services, issue routing, backlog coordinator                                                                                  |
| [crates/fabrica-observability/](../crates/fabrica-observability/)           | **Implementation** crate (lib): four-layer redacting NDJSON/pretty logger, host profiler, pluggable metrics sinks (`none`, `jsonl`, `otlp`), HTTP telemetry shipper, and live heartbeats                                                                                       |
| [crates/fabrica-copilot/](../crates/fabrica-copilot/)                       | **Implementation** crate (lib): non-interactive Copilot CLI harness (`setsid`, timeouts, tool-thrashing, RAII ephemeral dirs, `GH_CONFIG_DIR`, repair pass, log retention)                                                                                                     |
| [crates/fabrica-agent/](../crates/fabrica-agent/)                           | **Implementation** crate (lib): deterministic Stages 1–7 Issue Agent polling loop, CONWIP/claim, peer review, PR convergence, merge/reserved-path gate, follow-up & cleanup                                                                                                    |
| [fabrica-stage-decomposition](../crates/fabrica-stage-decomposition/)       | **Implementation** crate (lib): read-only single-issue drafting, prerequisite validation, independent critique and bounded revision                                                                                                                                            |
| [crates/fabrica-telemetry/](../crates/fabrica-telemetry/)                   | **Implementation** crate (lib): storage-agnostic idempotent telemetry ingestion pipeline, live fleet and rolling baseline projectors, GitHub timeline reconciler, Axum HTTP/SSE router, and `UiAssetSource`/OpenAPI 3.1.0 builder                                              |
| [crates/fabrica-telemetry-sqlite/](../crates/fabrica-telemetry-sqlite/)     | **Implementation** crate (lib): embedded SQLite (WAL) `TelemetryStore` adapter and forward-only Phase 1 schema migrations                                                                                                                                                      |
| [crates/fabrica-telemetry-postgres/](../crates/fabrica-telemetry-postgres/) | **Implementation** crate (lib): PostgreSQL 16+ `TelemetryStore` adapter (`rustls`), embedded forward-only migrations, and commit-safe SSE `seq` watermark                                                                                                                      |
| [crates/fabrica-runner/](../crates/fabrica-runner/)                         | **Binary** crate (bin): `fabrica` CLI (`run`, `init`, `doctor`, `render-prompt`, `pool`, `version`), config composition, signal setup, and startup diagnostics (see [CLI Reference](./cli.md))                                                                                 |
| [crates/fabrica-telemetry-api/](../crates/fabrica-telemetry-api/)           | **Binary** crate (bin): `fabrica-telemetry-api` executable, SQLite/PostgreSQL storage wiring, `--migrate-only`, `healthcheck`, `openapi` generator, `embed-ui` static asset wiring, and HTTP/SSE listener                                                                      |
| [webapp/](../webapp/README.md)                                              | Observability Web UI SPA (React 19, TypeScript 6.0, Vite 8, CSS Modules, OpenAPI-typed client, Oxlint/Prettier/Vitest/Playwright gates) embedded into `fabrica-telemetry-api` at build time                                                                                    |
| [docs/adrs/](../docs/adrs/README.md)                                        | Architecture Decision Records and decision index                                                                                                                                                                                                                               |
| [tools/](../tools/README.md)                                                | Repository provisioning, validation, CLI wrapper, lock helper, and PR scripts                                                                                                                                                                                                  |
| [.github/workflows/](../.github/workflows/ci.yml)                           | GitHub Actions CI for pull requests targeting `main`, pushes to `main`, and merge groups                                                                                                                                                                                       |
| [.devcontainer/](../.devcontainer/devcontainer.json)                        | Reproducible development container definition                                                                                                                                                                                                                                  |
| [AGENTS.md](../AGENTS.md)                                                   | Repository map and working conventions for coding agents                                                                                                                                                                                                                       |

[Binary wiring](../crates/fabrica-runner/src/main.rs) passes the configured runner and polling mode to [`fabrica_agent::runner::delivery::run`](../crates/fabrica-agent/src/runner/delivery.rs). Delivery selects the next poll, wait or exit from typed cycle outcomes. See the [workflow tests](../crates/fabrica-agent/src/runner/tests/feature_delivery.rs) and [observation tests](../crates/fabrica-agent/src/runner/tests/observation.rs) for the foreground and background boundaries.

## Development container setup

Open this repository in a Dev Container (VS Code Dev Containers, GitHub Codespaces, or the Dev Container CLI) to launch an environment pre-installed with `git`, `gh`, `copilot`, Node.js LTS, the pinned Rust toolchain (`rustfmt`, `clippy`), `sccache`, `jq`, `ripgrep`, and `shellcheck`.

The container configures npm globally via `/etc/npmrc` (`NPM_CONFIG_GLOBALCONFIG=/etc/npmrc`) to use the `https://packagefeedproxy.microsoft.io/npm/` registry proxy during feature installation and across every shell and Node.js version in the container, and sets `RUSTC_WRAPPER=sccache` (`SCCACHE_DIR=/var/cache/sccache`) for fast multi-worktree incremental Rust builds.

Verify the core tools, registry configuration, and local runner wrapper after the container finishes building:

```bash
git --version
gh --version
copilot --version
rustc --version
cargo --version
sccache --version
npm config get registry
./tools/cli version
./tools/cli doctor --log-format pretty
```

`./tools/cli` builds the workspace `fabrica` binary in Cargo release mode (`cargo build --release --package fabrica-runner --bin fabrica`) and `exec`s it directly with forwarded arguments without installing it globally.

## Common change recipes

Run these focused checks from the **repository root**. Parenthesized commands switch to `webapp/` for that step only. Before the first npm step, use the Node version in [package.json](../webapp/package.json) and run `(cd webapp && npm ci)`. Finish with `./tools/check`.

### Change a telemetry API contract

1. Update the [Rust request and response types](../crates/fabrica-core/src/telemetry_api.rs), [HTTP routes and handlers](../crates/fabrica-telemetry/src/http.rs) and [OpenAPI definitions](../crates/fabrica-telemetry/src/openapi.rs) together. Cover the wire behavior in [API integration tests](../crates/fabrica-telemetry-api/tests/api_integration.rs).
2. Regenerate [openapi.json](../crates/fabrica-telemetry-api/openapi.json) **before** [schema.d.ts](../webapp/src/api/generated/schema.d.ts). Commit both generated files, not hand edits. These headless commands need no `webapp/dist/`:

   ```bash
   cargo run --locked -p fabrica-telemetry-api --no-default-features -- openapi --output crates/fabrica-telemetry-api/openapi.json
   cargo test --locked -p fabrica-telemetry-api --no-default-features --test api_integration
   (cd webapp && npm run api:generate && npm run api:check)
   ```

3. Update [typed client](../webapp/src/api/client.ts) consumers, [stream handling](../webapp/src/api/stream.ts) if applicable, and affected page fixtures. Run `(cd webapp && npm run typecheck && npm run test -- src/api)` plus the affected page tests. See the [webapp scripts](../webapp/README.md#scripts). `api:check` compares TypeScript to JSON; the Rust test `openapi_json_is_fresh_byte_for_byte` compares JSON to Rust.

### Change telemetry storage

Start with the [`TelemetryStore` contract](../crates/fabrica-core/src/telemetry_api.rs). Implement the same behavior in [SQLite](../crates/fabrica-telemetry-sqlite/src/store.rs) and [PostgreSQL](../crates/fabrica-telemetry-postgres/src/store.rs). For schema changes, append forward-only SQL in each crate's `migrations/` and register it in each `src/migrations.rs`. Test upgrades as well as fresh databases. Put shared expectations in [store_conformance.rs](../crates/fabrica-telemetry-api/tests/store_conformance.rs), not in a dependency between adapters ([ADR 0012](./adrs/0012-rust-workspace-crate-architecture-and-testing.md)).

```bash
cargo test --locked -p fabrica-telemetry-sqlite -p fabrica-telemetry-postgres
cargo test --locked -p fabrica-telemetry-api --no-default-features --test store_conformance
```

SQLite runs locally. **Live PostgreSQL is opt-in** for both commands: export `FABRICA_TEST_POSTGRES_URL` pointing to a disposable PostgreSQL 16+ database with permission to create schemas. Without it, PostgreSQL cases can report success without exercising a database. [CI](../.github/workflows/ci.yml) supplies the URL and pulls the official PostgreSQL 16 image directly from `mirror.gcr.io/library/postgres:16` to avoid Docker Hub's anonymous pull quota on shared runners.

### Add or change a UI route

1. Register the page in [App.tsx](../webapp/src/App.tsx), then update navigation and internal link builders in [routes.ts](../webapp/src/lib/routes.ts). Preserve URL scope via [filters.ts](../webapp/src/lib/filters.ts) and [the shell](../webapp/src/shell/ShellContext.tsx). Use [validated GitHub links](../webapp/src/lib/githubLinks.ts) for external destinations.
2. Test deep links, encoded `[bot]` names and [scope changes that must clear stale data](../webapp/src/pages/issues/IssueDetailPage.test.tsx). Run `(cd webapp && npm run test -- src/App.test.tsx src/lib src/pages/issues)` (replace `issues` with the affected page). Extend the [navigation spec](../webapp/e2e/csp-navigation-scoping.spec.ts) for browser behavior.
3. `./tools/check` runs Vitest, **not Playwright**. CI's `webapp-e2e` job runs the browser suite. To run one [browser spec locally](../webapp/AGENTS.md#browser-e2e-tests-playwright), install Chromium once, then rebuild the bundle and the default `embed-ui` binary in that order after UI edits:

   ```bash
   (cd webapp && npm run test:e2e:install) # Once per machine
   (cd webapp && npm run build)
   cargo build --locked -p fabrica-telemetry-api --features embed-ui
   (cd webapp && npm run test:e2e -- e2e/csp-navigation-scoping.spec.ts)
   ```

### Change a stage prompt or output

Edit the [built-in template](../crates/fabrica-core/prompts/) and [renderer](../crates/fabrica-core/src/prompt.rs). If the response changes, align `immutable_output_contract` with [typed parsing and validation](../crates/fabrica-core/src/output.rs), then check [harness repair](../crates/fabrica-copilot/src/harness.rs) and [agent verdict handling](../crates/fabrica-agent/src/runner.rs). Keep the safety and output envelope intact ([ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md)). Test valid and malformed responses, the resulting stage action and [end-to-end stage wiring](../crates/fabrica-runner/tests/stage_harness.rs).

```bash
cargo test --locked -p fabrica-core --lib -- prompt::tests output::tests
cargo test --locked -p fabrica-copilot -p fabrica-agent --lib
cargo test --locked -p fabrica-runner --test stage_harness
```

### Change configuration

Define the field, default, override handling and validation in [config.rs](../crates/fabrica-core/src/config.rs). Wire applicable flags through [CLI arguments](../crates/fabrica-runner/src/cli.rs) and the [loader](../crates/fabrica-runner/src/config_loader.rs) to the consumer. Keep the [init template](../crates/fabrica-core/templates/config.yml), [repository settings](../.fabrica/config.yml) where needed, and [CLI reference](./cli.md#configuration-precedence) in sync.

Test omitted and invalid values and precedence (CLI over environment over YAML over defaults) with `cargo test --locked -p fabrica-core --lib -- config::tests init::tests` and the [CLI tests](../crates/fabrica-runner/tests/cli.rs) (`cargo test --locked -p fabrica-runner --test cli`). Use `--config .fabrica/config.yml` with the preview below to exercise local YAML.

### Change a GitHub marker

Check grammar, version, allowed surface, trust tier and scope against [ADR 0016](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md) before changing the [shared formatter and parser](../crates/fabrica-core/src/marker.rs) and [runner consumers](../crates/fabrica-agent/src/runner.rs). Keep Markdown stripping before extraction and verify actor permissions and entity/SHA scope before acting. Local stage output delimiters are not GitHub markers.

Test round trips, fenced or quoted examples, malformed fields, wrong actors and stale scope. Verify rejection fails closed and emits redacted `marker.rejected` diagnostics with `cargo test --locked -p fabrica-core -p fabrica-agent marker`.

### Change agent guides or scoped instructions

Keep [root guidance](../AGENTS.md) short. Put path-specific rules in the nearest subsystem `AGENTS.md` or an [instruction file](../.github/instructions/) with `applyTo`; keep module details in crate READMEs. Check local sizes against [prompt budgets](./adrs/0003-stage-prompts-contracts-observability.md#context-injection-budgets-and-deterministic-truncation) and preview a representative review:

```bash
wc -c AGENTS.md crates/AGENTS.md .github/instructions/rust.instructions.md
cargo run --locked -p fabrica-runner -- render-prompt --source worktree --stage review --issue 42 --pr 55 --changed-file crates/fabrica-core/src/config.rs
cargo test --locked -p fabrica-core -p fabrica-git scoped_guides
cargo test --locked -p fabrica-runner --test stage_harness
```

The [Stage 4 harness](../crates/fabrica-runner/tests/stage_harness.rs) renders the checked-out guides with [repository budgets](../.fabrica/config.yml) for Rust, root Cargo and toolchain files, webapp, and a mixed change across all guide directories. Extend the mixed case when adding a guide or instruction scope. A match alone does not guarantee the last rule survived: the harness checks the rendered text and fails on `scoped_guides` or `total_prompt` truncation, reporting source sizes, requested bytes and the limit. ADR packing is separate. Links such as the [ADR authoring checklist](../.github/instructions/adr-authoring.md) do not inject the referenced file.

`--source worktree` previews uncommitted guides, ADRs and prompt overrides with synthetic issue/PR data. Compare with `--source origin` (the [default preview](./cli.md#fabrica-render-prompt)) to see what the [default-branch loader](../crates/fabrica-git/src/origin_main.rs) reads. Use `--config .fabrica/config.yml` to test local configuration with either source. To supply issue text and check cited ADR summaries against built-in templates, use [offline `--fixture`](./cli.md#preview-an-unmerged-guide) **instead of** `--source`.

Repeat `--changed-file` to check combined scope. Inspect `prompt.truncated` warnings on stderr: `prompts.budgets.scoped_guides_bytes` covers matched guides together; root guidance and the rest of the prompt count toward `total_prompt_bytes`. The ADR index and summaries share `adrs_bytes`.

Changes to `**/AGENTS.md`, `.github/instructions/**`, `.fabrica/**` or built-in prompt templates require human sign-off at Stage 6 (`needs-human`); see [merge.require_human_paths](../.fabrica/config.yml).

## Validating and submitting changes

For interactive contributions, work on a dedicated feature branch and run `./tools/check` before committing. It validates the branch, Conventional Commits, Markdown, ADRs, webapp and locked Rust workspace. Both the [local Rust checks](../tools/README.md#toolscheck) and CI's `rust-clippy` job run `cargo check --locked -p fabrica-core --all-targets` separately so other crates cannot mask missing features in core or its tests. Then create a Conventional Commit and pull request, or use `./tools/pr` to automate those steps. [Managed stages](../AGENTS.md#execution-mode) leave publishing to the runner.

```bash
git checkout -b feat/short-description
./tools/check
./tools/pr --all -m "feat: describe your change"
```

[CI](../.github/workflows/ci.yml) runs the same jobs for pull requests targeting `main`, pushes to `main` and merge groups. `check` runs `./tools/check --skip-rust --skip-webapp` in parallel with `webapp`, `rust-fmt`, `rust-clippy`, and `rust-test`. Clippy and workspace build/tests run without default features. `rust-embed-ui` and `webapp-e2e` consume the same run's `webapp-dist` artifact to verify embedded serving and run [browser tests](../webapp/README.md#browser-e2e-tests-playwright), respectively. Run the full `./tools/check` locally.

On `merge_group`, every job checks out and verifies the combined commit before building, testing or downloading artifacts. This does not enable a queue. See [merge queue verification](./operations.md#verify-merge-queue-ci-before-enforcement) before requiring one.

For the authoritative four-kind Rust crate architecture (Kit, Contract, Implementation, and Binary dependency boundaries, workspace map, and composition-root testing), see [ADR 0012](./adrs/0012-rust-workspace-crate-architecture-and-testing.md) and [.github/instructions/rust.instructions.md](../.github/instructions/rust.instructions.md). For backlog locking and script usage, see [tools/README.md](../tools/README.md).

### Regression check: authored Drafts must target the default branch

Tier 1c must skip an authored Draft targeting another branch **before reading CI**.
If the [linkage test](../crates/fabrica-agent/src/runner/tests/closing_linkage.rs) fails,
apply `can_advance_owned_pr` before queue reconciliation and recheck the live PR before promotion.
Compare `base_ref` exactly with the resolved default, not a literal `main` or a case-folded name.
The test runs in `./tools/check` through the ordinary Rust suite, without a model call or any
change to CI, independent review or protected-path sign-off. To isolate it:

```bash
cargo test --locked -p fabrica-agent --lib tier1c_checks_and_promotes_only_drafts_on_the_exact_default_branch
```

**Evidence.** The focused sample was five consecutive first-parent merges on 2026-12-17,
`2e980a3c` through `1f67815f` inclusive. We matched recorded Stage 4 blockers to
implemented Stage 5a dispositions, the commit diff and approving re-review. We counted
the defect once per PR, excluding duplicate reports, disputed or stylistic
comments and unrelated findings. Only two PRs qualified for this invariant:

* [#1014, review 6401090707](https://github.com/timfpark/fabrica/pull/1014#pullrequestreview-6401090707): `ced3944f` checked the base too late, letting a retargeted queued PR hide work for the same issue. `d54fd8ff` filtered discovery before CI and rechecked the live Draft.
* [#1022, review 6401698925](https://github.com/timfpark/fabrica/pull/1022#pullrequestreview-6401698925): on a separate branch predating #1014, `0425c2c7` omitted the base from the extracted decision policy. `486157ac` integrated the earlier fix and added `WrongBaseBranch` to the shared policy.

Applying only the test diff to each snapshot reproduced both failures: both reviewed
heads promoted all three green Drafts linked to one issue. Both corrections read CI
and promoted only the Draft targeting `trunk`, not `main` or `Trunk`. This exercises
observable reads and writes across two implementations, not source text. There were
no false alarms on four later clean snapshots (`7248ea66`, `4ac14089`, `b80c300f`,
`061f422d`). On the last snapshot the median paired increase was **0.29 ms** across
31 pairs of warm, single-threaded `closing_linkage` runs, alternating which ran first
with and without the new test (`--skip`), excluding compilation.

**Measure adoption.** Compare equal 30-day merge windows before and after adoption,
excluding the adoption PR. Include every distinct PR changing Tier 1c authored selection,
shared eligibility or Draft promotion, including those with no blockers. Report confirmed
repeats per relevant PR using the same exclusions, distinct corrective Stage 5a rounds
per PR and [backward-loop credits](./adrs/0032-delivery-efficiency-analytics.md#4-waste-rework-and-other-expenditure)
per cost- and pass-complete relevant PR. Report counts, missing coverage and false alarms
alongside rates. Fixture success alone does not demonstrate savings.
