---
title: "ADR 0010: Deterministic Test-Validity and Test-Suite Integrity Verification"
description: Defines per-change-class test-validity invariants, isolated base-plus-tests verification worktrees, structured non-vacuity and failure classification, anti-weakening suite integrity checks, argv-only command security, PR validation evidence, and telemetry baseline isolation
author: Tim Park
ms.date: 2026-12-12
ms.topic: concept
subsystems:
  - agent
  - config
  - observability
keywords:
  - adr
  - test validity
  - suite integrity
  - regression testing
  - anti-weakening
  - worktree
  - observability
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-12); amended 2026-12-15 by [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) (publishes `fabrica/test-validity` native Check Runs with bounded inline `output.annotations` alongside the canonical `fabrica:test-validity` PR-body marker); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds pre-push test-validity and test-suite integrity verification to Stages 3 and 5 and extends `.fabrica/config.yml`), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds `change_class` to Stage 2 `readiness`, `regression_tests` and `intentional_test_removals` to Stages 3/5, `bug` label on Stage 7 `"bug"` follow-ups, runner-rendered red/green evidence in PR `## Validation`, and `test_validity.*` NDJSON events with `source: "test_validity"`), and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (excludes `source: "test_validity"` from `execution_baselines` projections).
* Subsystems: `agent`, `config`, `observability`
* **Per-change-class invariants:** Every non-exempt PR is classified deterministically (`bug_fix`, `feature`, `refactor`, `test_only`, or `exempt`) from path filters, issue labels (`bug`), Stage 2 `readiness` classification, and diff fallback:
  * `bug_fix`: at least one declared regression test MUST fail with an `assertion_failure` on the `base-plus-tests` tree and pass on `head` (including flake reruns).
  * `feature`: new tests MUST pass on `head` (including flake reruns); compile failures on `base` due to new symbols are classified `inconclusive_compile_error` (not proof and not a gate failure), while a new test that passes on `base` is flagged `vacuous_passed_at_base`.
  * `refactor`: existing tests remain intact and green on both `base` and `head` with no deletions, new skip/ignore markers, or executed-test-count regressions.
  * `test_only`: new tests MUST pass on both `base` and `head` without weakening existing tests.
  * `exempt` (docs-only / config-only / non-watched paths): skips cleanly with verdict `skipped`, never `passed`.
* **What this gate does NOT prove:** Red→green proves only that a test distinguishes `base` from `head` (it fails without the production change and passes with it). It does **not** prove that the test asserts the right domain behavior, covers boundary conditions, or avoids testing a trivial side effect; semantic test relevance remains Stage 4 peer review's responsibility.
* **Declare-then-verify with inline-test support:** Stage 3/5 outputs declare `regression_tests` (and any `intentional_test_removals`), and the runner independently verifies declarations against `base` vs. `head` test listings (`list_command`). Dedicated test files are overlaid onto a separate disposable worktree rooted at `merge-base(origin/<default>, HEAD)`; co-located inline test modules (such as Rust `#[cfg(test)]` blocks) are grafted via a deterministic syntax-aware splicer in `fabrica-core`. The feature worktree is never mutated.
* **Non-vacuity, anti-weakening, and argv-only security:** The gate requires structured per-test output (JUnit XML or native runner JSON), rejects zero-test matches (`running 0 tests`), classifies base failures (`assertion_failure`, `compile_error`, `setup_or_infra_error`, `timeout`, `passed_at_base`), reruns new tests at `head` to catch flakiness, and detects deleted tests, newly added skip/ignore/focus markers, executed-test-count regressions, and test-config edits. Commands execute as explicit `argv` arrays (never `sh -c`) with strict test-ID validation and scrubbed environments, exclusively on author runners or in CI via `fabrica verify-tests`—never on Stage 4 reviewer hosts.
* **Opt-in rollout, evidence, and baseline isolation:** `checks.test_validity.mode` (`off | advisory | enforce`) defaults to `off` so existing adopters are unaffected. In `enforce` mode, failures feed `limits.max_local_fix_attempts`. The runner renders a `base_sha`/`head_sha`-pinned red/green evidence table into PR `## Validation`, emits canonical `test_validity.*` NDJSON events, and tags test-validity commands with `source: "test_validity"` so [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `execution_baselines` stay uncontaminated.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) runs a deterministic pre-push verification command (`checks.local_command`) and waits for CI before peer review and merge. A green suite proves that tests pass *with* a PR's changes, but it does not prove that new or modified tests would *fail without* the production change, nor that existing tests were left intact.

Autonomous coding agents iterate against exit codes until checks turn green, which creates predictable vacuous failure modes:

* Tautological or over-mocked regression tests that pass equally well on `main` before the fix
* Softened assertions or deleted tests that silence a regression instead of fixing the root cause
* Newly introduced skip, ignore, or focus markers (`#[ignore]`, `.skip`, `.only`, `@pytest.mark.skip`, `t.Skip`) that shrink effective test coverage
* Test filters that silently match zero tests (for example, `cargo test nonexistent_filter` exits `0` with `running 0 tests`)

Fabrica currently expresses this discipline only in prose (`.github/instructions/rust.instructions.md` asks agents to write failing tests first; ADR 0002 Stage 5b forbids weakening tests to mask upstream breaks). Prior art in [Copilot Cowork](../previous-work/lessons_from_building_copilot_cowork.md) (hunting for tests that still pass if the change is reverted, and shipping every check with a test that makes it fail on purpose) and [Harness Engineering](../previous-work/harness_engineering.md) (reproducing bugs before fixing them) demonstrates that deterministic tooling, not prompt reminders alone, closes these gaps.

This ADR establishes a runner-enforced, evidence-producing verification gate sequenced ahead of Issue #21 so #21 can generalize the same `checks.*` gate conventions (`mode`, `timeout_seconds`, path filters) rather than introducing a competing schema.

## Decisions

### 1. Per-change-class invariants and trigger resolution

#### Change classes and required invariants

Every verification run resolves the PR to exactly one `ChangeClass` with a deterministic pass/fail contract:

| Change class | Base-plus-tests requirement                                                                                 | Head requirement                                             | Suite integrity requirement                               |
|--------------|-------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------|-----------------------------------------------------------|
| `bug_fix`    | Every declared regression test executes and fails with `assertion_failure` (>= 1 regression test required)  | Every targeted test passes on `head` and all flake reruns    | No unapproved deletions, new skips/ignores, or count drop |
| `feature`    | `assertion_failure` -> `red_to_green`; `compile_error` -> `inconclusive`; `passed_at_base` -> `vacuous`     | Every targeted test passes on `head` and all flake reruns    | No unapproved deletions, new skips/ignores, or count drop |
| `refactor`   | Existing tests unchanged and green on `base`; any added tests may pass on `base` (`verified_base_green`)    | Existing and added tests pass on `head` and all flake reruns | No unapproved deletions, new skips/ignores, or count drop |
| `test_only`  | New tests execute and pass on `base` (`verified_base_green`)                                                | New tests pass on `head` and all flake reruns                | No unapproved deletions, new skips/ignores, or count drop |
| `exempt`     | Not executed                                                                                                | Not executed                                                 | Skipped cleanly with verdict `skipped` (never `passed`)   |

#### Deterministic trigger precedence

The runner determines `ChangeClass` using strict precedence so higher-trust repository metadata cannot be downgraded by model output:

1. **Path exemption check (highest precedence):** Compute changed files in `effective_base_sha..head_sha`. If every changed file matches `checks.test_validity.ignore_paths` or no changed file matches any configured suite's `watch_paths`, classify as `exempt` and emit verdict `skipped` (`reason: "exempt_paths"`). Docs-only and config-only PRs therefore skip cleanly with zero test overhead.
2. **GitHub `bug` label trigger:** If the target issue carries the `bug` label, classify as `bug_fix`. Two sources apply `bug`:
   * Human bug reports filed via `.github/ISSUE_TEMPLATE/bug-report.yml` (which already applies `needs-triage` and `bug`).
   * Stage 7 `followup` proposals whose [ADR 0003](./0003-stage-prompts-contracts-observability.md) `category` is `"bug"`. **Amendment to ADR 0003:** Stage 7 MUST apply both `needs-triage` and `bug` (rather than `needs-triage` alone) when filing `"bug"` follow-up issues so they inherit `bug_fix` verification once triaged.
3. **Stage 2 `readiness` classification:** **Amendment to ADR 0003:** Add an optional additive field `change_class` (`"bug_fix" | "feature" | "refactor" | "test_only" | "exempt" | null`, default `null`) to `ReadinessOutput`. When the issue lacks a `bug` label, the runner uses Stage 2's `change_class` (except that `exempt` from Stage 2 is ignored if watched source/test files actually changed in Stage 3).
4. **Deterministic diff fallback:** When neither the `bug` label nor Stage 2 `change_class` is present (for example, standalone `fabrica verify-tests` runs or legacy overrides), classify as `test_only` if every changed file matches a configured suite's dedicated `test_paths` and zero non-test files changed; otherwise default to `feature`.

### 2. Test identification: declare, then verify

#### Stage 3 and Stage 5 output contract additions

**Amendment to ADR 0003:** Preserve existing `tests_run` as an advisory record of commands the agent ran, and add two optional additive fields (defaulting to empty arrays for backward compatibility) to `ImplementationOutput`, `FeedbackOutput`, and `CiFixOutput`:

```json
{
  "regression_tests": [
    {
      "suite": "rust-workspace",
      "test_id": "fabrica-core/backlog::tests::parse_row_handles_escaped_pipe",
      "kind": "regression"
    }
  ],
  "intentional_test_removals": [
    {
      "suite": "rust-workspace",
      "test_id": "fabrica-core/legacy::tests::old_parser_behavior",
      "reason": "Removed deprecated v0 parser replaced by ADR 0004 parser"
    }
  ]
}
```

* `kind` is `"regression" | "new" | "modified"`.
* For `bug_fix`, `regression_tests` MUST include at least one entry with `kind: "regression"`; missing declarations fail in `enforce` mode (`missing_regression_declaration`) and warn in `advisory` mode.

#### Deterministic discovery and verification against test listings

The runner never trusts declarations alone:

1. Run each affected suite's `list_command` at `effective_base_sha` and `head_sha` to obtain canonical test ID sets `T_base` and `T_head`. For binary-scoped runners such as `cargo-nextest` (where `cargo nextest list --message-format json` keys testcases by `rust-suites` binary ID and `libtest-json` emits `<binary_id>$<test_name>`), `fabrica-core` normalizes every entry to the canonical `<binary_id>/<test_name>` ID (for example, `fabrica-core/backlog::tests::parse_row_handles_escaped_pipe` or `fabrica-core::cli/parses_config`).
2. Compute `added_tests = T_head \ T_base` and `removed_tests = T_base \ T_head`.
3. Validate that every declared `test_id` in `regression_tests` exists in `T_head`. Any declared ID missing from `T_head` fails with `invalid_declaration` (preventing hallucinated or misspelled names).
4. Build the verification target set as the union of all declared `regression_tests` and all undeclared `added_tests` (so an agent cannot bypass verification by omitting a new test from its JSON output).

#### Handling co-located inline tests and doctests

Path-based source/test separation fails for languages where tests share a file with production code—in Fabrica itself, 47 Rust source files contain inline `#[cfg(test)]` modules alongside production items, and production files may also contain `///` doctests. The runner therefore uses a two-tier overlay strategy when constructing the `base-plus-tests` tree:

1. **Dedicated test files** (changed files matching a suite's `test_paths`, such as `crates/*/tests/**/*.rs`, `webapp/src/**/*.test.ts`, or `tests/**/test_*.py`): copied verbatim from `head_sha` into the disposable base worktree.
2. **Co-located inline test modules** (changed files matching `watch_paths` but not `test_paths`, when the suite configures `inline_test_strategy: "rust_cfg_test"`): a pure, deterministic syntax-aware Rust splicer in `fabrica-core` extracts top-level `#[cfg(test)]` `mod` blocks from the `head` file and replaces (or appends to) the corresponding `#[cfg(test)]` block in the `base` file, leaving all production code at `effective_base_sha` untouched.
   * If a changed inline test references a brand-new symbol introduced in `head`, compilation on `base-plus-tests` fails cleanly and is classified `inconclusive_compile_error` (never misclassified as `assertion_failure`).
   * If the `base` file does not exist (brand-new source file in `head`), inline tests in that file cannot compile without the new file and are classified `inconclusive_new_file` (allowed for `feature`, insufficient alone for `bug_fix` unless an existing-code regression test is also present).
   * If a suite has `inline_test_strategy: "none"`, modified non-`test_paths` files are not spliced; any new tests listed in those files are reported as `inconclusive_inline_unsupported` so nothing fails silently.
3. **Doctests:** Rust doctests live inside production doc comments and frequently couple directly to changed signatures. Suites exclude doctests from base-plus-tests grafting by default (`include_doctests: false`) and report doctest additions explicitly in the validation summary as `doctest_head_only` rather than fabricating base results.

### 3. Isolated execution mechanics

#### Separate disposable verification worktree

The feature worktree is **never** mutated, stashed, or reverted during test-validity verification. Instead, `fabrica-git` creates a dedicated ephemeral worktree under the agent's existing worktree-as-cattle namespace ([ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)):

```text
<worktree_base>/<sanitized-agent-login>/verify-issue-<n>-<short-head>-<nonce>/
```

* Tracked with the same untracked owner/PID metadata under `<git-common-dir>/fabrica-worktrees/` so startup reaping cleans up orphaned verification worktrees after `SIGKILL` or host crashes.
* Checked out detached at `effective_base_sha`, populated with the test overlay (`base-plus-tests`), executed, and unconditionally removed via an RAII drop guard before the stage continues.
* Because the feature worktree stays untouched throughout, a crash or `SIGTERM` can never leave a branch with reverted production code waiting to be pushed.

#### Base SHA resolution and Stage 5 re-verification

* **Effective base SHA:** Always recompute `effective_base_sha = git merge-base origin/<default_branch> HEAD` immediately before running verification. Freezing the pre-Stage-3 `base_sha` would break after Stage 5c syncs `origin/main` (the PR may depend on newly landed `main` commits) and would diverge from the diff Stage 4 reviewers inspect on GitHub.
* **Re-run cadence:** Verification runs after `checks.local_command` passes and before every push in Stage 3 (`implementation`), Stage 5a (`feedback`), Stage 5b (`ci_fix`), and Stage 5c (`conflict_resolution` / `main` sync). Each run pins its evidence table and marker comment to the current `(effective_base_sha, head_sha)`.

#### Build-cache reuse and timeouts

* **Shared compilation cache:** The disposable verification worktree inherits `RUSTC_WRAPPER` (for example, `sccache`) and may use a dedicated agent-scoped verification target directory (`<worktree_base>/<sanitized-agent-login>/.verify-cache/target/`) separate from the feature worktree's `target/`. Separating the two target directories prevents interrupted base builds from invalidating feature incremental artifacts while keeping repeated base verifications warm across Stage 3/5 iterations.
* **Dedicated timeout:** Bounded by `checks.test_validity.timeout_seconds` (default `300`, independent of `checks.local_timeout_seconds`), enforced with POSIX process-group isolation (`setsid`) and graceful `SIGTERM` → `SIGKILL` teardown identical to `SystemLocalCheckRunner`.

### 4. Non-vacuity, failure classification, flakiness, and negative-control fixtures

#### Structured per-test results

Exit codes alone are forbidden as proof of test execution. Every configured suite MUST emit a structured per-test report in one of the supported formats, categorized by report transport:

* **File-based formats** (suite writes the report to `{report_path}`, which `run_command` MUST include):
  * `junit_xml` (universal fallback supported by `cargo-nextest`, Vitest, Jest, `pytest`, Go `gotestsum`, JUnit, NUnit)
  * `vitest_json`
  * `pytest_json`
* **Stdout-based formats** (runner captures child `stdout` directly as the structured report; `{report_path}` is omitted from `run_command`):
  * `cargo_libtest_json` (`cargo nextest run --message-format libtest-json` or `cargo test --format json` NDJSON; nextest's `<binary_id>$<test_name>` event names are normalized to `<binary_id>/<test_name>`)
  * `go_test_json` (`go test -json` NDJSON)

The pure parser in `fabrica-core` verifies that **every targeted `test_id` appears in the structured report** with an explicit executed status (`passed` or `failed`). If a command exits `0` with zero matching tests (for example, `cargo test <filter>` reporting `running 0 tests`) or omits any targeted test ID, the gate fails with `vacuous_zero_executed` or `missing_targeted_test`. When zero tests are targeted (for example, `exempt` paths), the gate reports verdict `skipped`—never `passed`.

#### Base failure classification taxonomy

Every targeted test executed on `base-plus-tests` receives one deterministic `BaseOutcome`:

| `BaseOutcome`              | Detection rule                                                               | Satisfies `bug_fix` red→green? | Effect on `feature` |
|----------------------------|------------------------------------------------------------------------------|--------------------------------|---------------------|
| `assertion_failure`        | Build succeeded, test ID present in structured report with status `failed`   | **Yes**                        | `red_to_green`      |
| `compile_error`            | Build/typecheck failed before test execution (empty report + build error)    | No (`inconclusive`)            | `inconclusive`      |
| `setup_or_infra_error`     | Harness/fixture bootstrap failure, missing tool, or crash outside test body  | No (`inconclusive`)            | `inconclusive`      |
| `timeout`                  | Command hit `checks.test_validity.timeout_seconds`                           | No (`inconclusive`)            | `inconclusive`      |
| `passed_at_base`           | Test ID present in structured report with status `passed`                    | **No (fails gate)**            | Flagged `vacuous`   |
| `missing_targeted_test`    | Targeted test ID absent from structured report (including 0 tests run)       | **No (fails gate)**            | **Fails gate**      |

#### Flakiness detection at head

To prevent nondeterministic tests from passing by luck, the runner re-executes newly added and declared regression tests on `head` `checks.test_validity.flake_reruns` additional times (default `1`, meaning 2 consecutive passes are required; set `0` to disable, max `5`). Any test that passes on the initial `head` run and fails on a rerun is classified `flaky_at_head` and fails the gate.

#### Mandatory negative-control fixtures ("fail on purpose")

Following [Copilot Cowork](../previous-work/lessons_from_building_copilot_cowork.md)'s rule that every check ships with a test that makes it fail on purpose, the implementation MUST include deterministic test fixtures verifying that the gate rejects:

1. A `bug_fix` PR with a tautological regression test (`assert!(true)`) that passes at `base` (`passed_at_base`)
2. A test filter matching zero tests (`running 0 tests`, `vacuous_zero_executed`)
3. A PR that deletes an existing test without a valid `intentional_test_removals` entry
4. A PR that adds a new `#[ignore]`, `.skip(`, `.only(`, `@pytest.mark.skip`, or `t.Skip(` marker
5. A base compile error that exits non-zero without executing the test (classified `compile_error`, never `assertion_failure`)
6. A flaky test that passes on run 1 and fails on run 2 (`flaky_at_head`)

### 5. Test-suite integrity (anti-weakening)

Alongside red→green checks, the runner runs four deterministic anti-weakening checks on `effective_base_sha..head_sha`:

| Signal                      | Deterministic detection method                                                                          | Default policy (`enforce` mode)                                          | Default policy (`advisory` mode) |
|-----------------------------|---------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------|----------------------------------|
| Deleted tests               | `removed_tests = T_base \ T_head` via `list_command` diff                                               | **Blocking** unless in `intentional_test_removals` (surfaced in PR)      | Advisory warning                 |
| Focus markers               | Added diff lines (`+`) matching `.only(`, `fit(`, `fdescribe(` in test files or inline test blocks      | **Blocking** unconditionally (focus markers silently drop the suite)     | Advisory warning                 |
| New skip / ignore / xfail   | Added diff lines (`+`) matching language skip/ignore/xfail markers (listed below)                       | **Blocking** unless justified and surfaced in PR evidence                | Advisory warning                 |
| Executed-test-count drop    | `executed_head < executed_base` (net of approved `intentional_test_removals`) per suite                 | **Blocking** (catches table-driven / parameterized loop emptying)        | Advisory warning                 |
| Test-selection config edits | Diff touches `checks.test_validity.test_config_paths` (`vitest.config.*`, `pytest.ini`, `tools/check`)  | **Advisory** (highlighted in PR evidence for Stage 4 review)             | Advisory warning                 |

Built-in skip/ignore/xfail patterns scanned on added (`+`) test lines cover Rust (`#[ignore`, `#[cfg(any())]`), JS/TS (`.skip(`, `xit(`, `xdescribe(`, `xtest(`, `test.fixme(`), Python (`@pytest.mark.skip`, `@pytest.mark.xfail`, `@unittest.skip`, `pytest.skip(`), and Go (`t.Skip(`, `t.Skipf(`, `t.SkipNow(`). Note that `tools/check` is also protected by `merge.require_human_paths` in [ADR 0002](./0002-issue-agent-lifecycle.md).

### 6. Command contract and security

#### Argv-only execution with strict test-ID validation

`checks.local_command` executes a static repository-owned string via `sh -c`. By contrast, test-validity commands pass agent-authored or diff-discovered `test_id` values. To eliminate command-injection and argument-injection vectors:

* `list_command` and `run_command` MUST be specified as explicit `argv` arrays (`Vec<String>`), executed directly via `Command::new(&argv[0]).args(&argv[1..])` without a shell (`sh`, `bash`, `cmd`, or `powershell` wrappers are rejected by `fabrica doctor` and config validation).
* `run_command` supports structured placeholders: `{test_id}` (the full canonical test ID) — or, for binary-scoped runners such as `cargo-nextest` using `<binary_id>/<test_name>` IDs, the pair `{binary_id}` and `{test_name}` derived by splitting `test_id` on its single `/` — plus `{report_path}` (an ephemeral file path created by the runner inside `$TMPDIR` or the verification scratch directory, required for file-based `report_format`s and omitted for stdout-based formats where the runner captures `stdout` directly).
* Every `test_id` is validated by `fabrica-core` against a strict allowlist (`^[A-Za-z0-9_.:/\-\[\] ]{1,256}$`), rejecting control characters, NUL bytes, newlines, shell metacharacters, filter-expression operators (`(`, `)`, `&`, `|`, `~`, `=`), and leading `-` characters that could be parsed as flags. When a suite uses `{binary_id}` / `{test_name}`, the runner additionally verifies that `test_id` contains exactly one `/` separating non-empty `binary_id` and `test_name` components with no whitespace.
* Child processes inherit the same scrubbed environment as `SystemLocalCheckRunner` (removing `GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_GITHUB_TOKEN`, `COPILOT_PROVIDER_*`, and setting `GIT_TERMINAL_PROMPT=0`). A suite may declare an optional static `env` map (`BTreeMap<String, String>`, default empty) for non-secret runner flags (such as `NEXTEST_EXPERIMENTAL_LIBTEST_JSON: "1"`), applied after scrubbing; config validation and `fabrica doctor` reject blocked security-sensitive keys (`GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_*`, `LD_PRELOAD`, `DYLD_*`, `PATH`, `GIT_ASKPASS`, `GIT_SSH_COMMAND`).

#### Execution boundary (preserving ADR 0003 read-only review)

Test-validity verification executes **only** on:

* The authoring Issue Agent runner (Stages 3, 5a, 5b, 5c) inside its isolated disposable worktree
* GitHub Actions CI (optionally) via the shared `fabrica verify-tests` subcommand

It **never** executes on Stage 4 peer-reviewer hosts. Peer reviewers remain strictly read-only per [ADR 0003](./0003-stage-prompts-contracts-observability.md) and inspect the runner-rendered red/green evidence table in the PR description.

### 7. Configuration, enforcement, PR evidence, telemetry, and crate placement

#### Additive `.fabrica/config.yml` schema

All keys live under `checks.test_validity` and are strictly additive to `version: 1`. The `mode`, `timeout_seconds`, and `ignore_paths` / `watch_paths` shape is intentionally uniform so Issue #21 can generalize `checks.*` gates cleanly:

```yaml
checks:
  local_command: ./tools/check
  local_timeout_seconds: 600
  test_validity:
    mode: off                     # off | advisory | enforce (default: off)
    timeout_seconds: 300          # Dedicated per-command wall-clock timeout
    flake_reruns: 1               # Additional head runs for new/regression tests (0..=5)
    ignore_paths:                 # PRs touching only these globs skip cleanly
      - docs/**
      - "**/*.md"
      - .github/ISSUE_TEMPLATE/**
    test_config_paths:            # Edits flagged as advisory for Stage 4 review
      - tools/check
      - .config/nextest.toml
      - "**/vitest.config.*"
      - "**/pytest.ini"
    integrity:
      block_removed_tests: true
      block_new_skip_markers: true
      block_count_regression: true
    suites: []                    # Required when mode != off
```

* **`fabrica init` impact:** `starter_config_yml` keeps `checks.test_validity` omitted (or commented with `mode: off`) so newly initialized repositories remain zero-config and parse identically to `FabricaConfig::default()`.
* **`fabrica doctor` impact:** When `checks.test_validity.mode != off`, `fabrica doctor` validates that: (1) `suites` is non-empty with unique IDs, (2) every `list_command[0]` and `run_command[0]` executable resolves on `PATH` and is not a shell interpreter (`sh`, `bash`, `zsh`), (3) `run_command` contains `{test_id}` (or both `{binary_id}` and `{test_name}`), and contains `{report_path}` if and only if `report_format` is file-based (`junit_xml`, `vitest_json`, `pytest_json`; stdout-based formats `cargo_libtest_json` and `go_test_json` omit `{report_path}` and parse captured `stdout`), (4) `report_format` is recognized, (5) all path globs compile cleanly, and (6) any optional per-suite `env` keys are valid POSIX variable names excluding blocked security-sensitive variables.

#### Enforcement modes and retry budget

* `off` (default): gate does not run; existing adopters see zero behavioral change.
* `advisory`: gate runs before push, renders the PR `## Validation` evidence table, emits NDJSON telemetry, and logs violations without blocking the push.
* `enforce`: gate violations block `git push` and feed structured diagnostics (failing test IDs, `BaseOutcome`, anti-weakening findings) into the existing bounded local fix loop (`limits.max_local_fix_attempts`, default `2`, shared with `checks.local_command`). Exhausting `limits.max_local_fix_attempts` escalates to `needs-human` using the existing ADR 0002 escalation path.

#### Runner-rendered PR `## Validation` evidence table

**Amendment to ADR 0003:** When `checks.test_validity.mode != off`, the runner appends a `### Test Validity & Suite Integrity` subsection to the PR's `## Validation` body, pinned to exact 40-character commit SHAs via a canonical HTML marker comment:

```markdown
### Test Validity & Suite Integrity

<!-- fabrica:test-validity v=1 base=1111111111111111111111111111111111111111 head=2222222222222222222222222222222222222222 class=bug_fix mode=enforce verdict=passed -->

* **Change class:** `bug_fix` (trigger: `label:bug`) | **Mode:** `enforce` | **Verdict:** `passed`
* **Commits:** base `1111111` → head `2222222`
* **Suite integrity:** `rust-workspace`: 312 → 313 tests (+1 added, 0 removed, 0 new skip/ignore markers)

| Suite          | Test ID                                                       | Source   | Base                | Head     | Flake rerun    | Outcome        |
|----------------|---------------------------------------------------------------|----------|---------------------|----------|----------------|----------------|
| rust-workspace | `fabrica-core/backlog::tests::parse_row_handles_escaped_pipe` | declared | `assertion_failure` | `passed` | `passed` (1/1) | `red_to_green` |
```

On Stage 5a/5b/5c pushes, the runner updates the `### Test Validity & Suite Integrity` section so Stage 4 reviewers always inspect evidence matching the current `headRefOid`.

#### Canonical NDJSON telemetry and baseline isolation

**Amendment to ADR 0003 and ADR 0007:**

* Add three canonical NDJSON events to `fabrica-core::telemetry::events`:
  * `test_validity.started` (`change_class`, `trigger_source`, `mode`, `base_sha`, `head_sha`, `suites`)
  * `test_validity.completed` (`change_class`, `trigger_source`, `mode`, `verdict`, `base_sha`, `head_sha`, `base_test_count`, `head_test_count`, `added_tests_count`, `suite_test_counts` as `[{suite, base_count, head_count, added_count, removed_count}]`, `targeted_count`, `red_to_green_count`, `vacuous_count`, `inconclusive_count`, `flaky_count`, `removed_tests_count`, `added_skip_markers_count`, `duration_ms`)
  * `test_validity.integrity_violation` (`suite`, `kind`, `test_id`, `path`, `blocking`)
* Add `CommandSource::TestValidity` (`source: "test_validity"`) to `fabrica-core::telemetry::CommandSource`. Every `command.completed` event emitted by test-validity runs (test listing, base-overlay runs, and head flake reruns) MUST set `source: "test_validity"`.
* **ADR 0007 baseline isolation:** `crates/fabrica-telemetry`'s `project_command_completed` projector MUST exclude `source == "test_validity"` from `execution_baselines` so targeted base-overlay and flake-rerun timings never contaminate rolling `runner_gate` or `copilot_tool` build/test baselines.

#### Shared CLI subcommand and crate placement

Expose `fabrica verify-tests` so developers, agents, and GitHub Actions CI run the exact same deterministic gate:

```text
fabrica verify-tests [--base <ref>] [--head <ref>] [--change-class <class>] [--declare <suite:test_id>...] [--format text|json]
```

Logic is placed strictly according to Fabrica's Rust crate-kind matrix (`.github/instructions/rust.instructions.md`):

| Crate               | Kind           | Responsibility for ADR 0010                                                                                                                 |
|---------------------|----------------|---------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`      | Contract       | Pure config/verdict types, report parsers, test-ID validator, anti-weakening scanner, Rust `#[cfg(test)]` splicer, PR renderer, port traits |
| `fabrica-git`       | Implementation | Disposable verification worktree lifecycle (`create_verification_worktree`, `apply_test_overlay`, RAII drop, PID metadata, `merge-base`)    |
| `fabrica-agent`     | Implementation | `SystemTestValidityRunner` (argv-only `setsid` execution), Stage 3/5 orchestration, `max_local_fix_attempts` loop, PR updates, telemetry    |
| `fabrica-telemetry` | Implementation | `execution_baselines` projection filter excluding `source == "test_validity"`                                                               |
| `fabrica-runner`    | Binary         | `fabrica verify-tests` CLI subcommand, `fabrica doctor` validation, `fabrica init` config template, and adapter composition wiring          |

### 8. Worked examples

#### Worked example 1: Fabrica's Rust workspace (inline `#[cfg(test)]` modules)

Configuration in `.fabrica/config.yml`:

```yaml
checks:
  test_validity:
    mode: enforce
    timeout_seconds: 300
    flake_reruns: 1
    suites:
      - id: rust-workspace
        watch_paths:
          - Cargo.toml
          - Cargo.lock
          - crates/**
        test_paths:
          - crates/*/tests/**/*.rs
        inline_test_strategy: rust_cfg_test
        include_doctests: false
        env:
          NEXTEST_EXPERIMENTAL_LIBTEST_JSON: "1"
        list_command:
          - cargo
          - nextest
          - list
          - --workspace
          - --locked
          - --message-format
          - json
        run_command:
          - cargo
          - nextest
          - run
          - --workspace
          - --locked
          - --no-fail-fast
          - --message-format
          - libtest-json
          - -E
          - "binary_id(={binary_id}) & test(={test_name})"
        report_format: cargo_libtest_json
```

Execution trace for a bug fix in `crates/fabrica-core/src/backlog.rs` (which contains both production code and an inline `#[cfg(test)] mod tests` block):

1. Issue #142 carries label `bug` → runner resolves `ChangeClass::BugFix` (`trigger: label:bug`).
2. Stage 3 fixes the parser bug in `crates/fabrica-core/src/backlog.rs`, adds `fn parse_row_handles_escaped_pipe()` inside `#[cfg(test)] mod tests`, commits, and declares `fabrica-core/backlog::tests::parse_row_handles_escaped_pipe` in `regression_tests`.
3. `checks.local_command` (`./tools/check`) passes on `head`.
4. Runner computes `effective_base_sha = git merge-base origin/main HEAD`, runs `list_command` at `base` and `head`, normalizes nextest's `rust-suites` entries to `<binary_id>/<test_name>`, confirms `fabrica-core/backlog::tests::parse_row_handles_escaped_pipe` is in `T_head \ T_base` and `removed_tests` is empty, and scans `+` diff lines for new `#[ignore]` markers (0 found).
5. `fabrica-git` creates `<worktree_base>/<agent>/verify-issue-142-<sha>-<nonce>/` at `effective_base_sha`. `fabrica-core`'s `rust_cfg_test` splicer grafts only the `#[cfg(test)] mod tests` block from `head`'s `backlog.rs` into `base`'s `backlog.rs`, leaving `base`'s buggy parser intact.
6. Runner executes `run_command` (argv-only, no shell, injecting the suite's allowlisted `NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1` after credential scrubbing) targeting `binary_id=fabrica-core` and `test_name=backlog::tests::parse_row_handles_escaped_pipe` on the disposable worktree, captures `stdout` as the `cargo_libtest_json` report (normalizing `fabrica-core$backlog::tests::parse_row_handles_escaped_pipe` to the canonical ID), and confirms `BaseOutcome::AssertionFailure`.
7. Runner executes the same targeted test on `head` (initial + 1 flake rerun) and confirms 2/2 `passed`.
8. RAII drop removes the disposable worktree, the runner emits `test_validity.completed` (with `command.completed` events tagged `source: "test_validity"`), and renders the red→green table into the PR's `## Validation` section before pushing.

#### Worked example 2: TypeScript / Vitest (`webapp/` per ADR 0009) and Python / `pytest`

Because `webapp/` places tests in dedicated `*.test.ts` / `*.test.tsx` files, no inline splicing is needed:

```yaml
checks:
  test_validity:
    mode: enforce
    suites:
      - id: webapp-vitest
        watch_paths:
          - webapp/src/**
          - webapp/package.json
        test_paths:
          - webapp/src/**/*.test.ts
          - webapp/src/**/*.test.tsx
        inline_test_strategy: none
        list_command:
          - npx
          - --prefix
          - webapp
          - vitest
          - list
          - --json
        run_command:
          - npx
          - --prefix
          - webapp
          - vitest
          - run
          - --reporter=junit
          - --outputFile={report_path}
          - -t
          - "{test_id}"
        report_format: junit_xml
      - id: python-pytest
        watch_paths:
          - src/**/*.py
          - tests/**/*.py
        test_paths:
          - tests/**/test_*.py
        inline_test_strategy: none
        list_command:
          - pytest
          - --collect-only
          - -q
        run_command:
          - pytest
          - --junitxml={report_path}
          - "{test_id}"
        report_format: junit_xml
```

In `webapp-vitest`, a bug fix adding a test in `webapp/src/api/stream.test.ts` copies `stream.test.ts` verbatim onto `effective_base_sha` in the disposable worktree, verifies JUnit XML reports a failure at `base` and passes at `head` (plus flake rerun), and blocks any `+` diff line introducing `.skip(`, `.only(`, or `xit(`.

## Alternatives considered

### 1. Diff-scoped mutation testing (for example, `cargo mutants --in-diff`)

* **Pros:** Requires no test/source classification or inline-module splicing, and evaluates test strength for new features as well as bug fixes.
* **Cons:** Substantially higher CPU/wall-clock cost (recompiling and running tests once per mutant), ecosystem-specific tooling, and generates **zero mutants** for test-only diffs—so it cannot detect deleted tests, added `#[ignore]`/`.skip` markers, or count regressions.
* **Decision:** Rejected as the primary gate; may be evaluated later as an optional complementary signal for high-criticality crates.

### 2. Reproduce-first, two-phase Stage 3

* **Pros:** Running a dedicated "write failing test first" Copilot session and having the runner assert failure before starting the fix session avoids inline test splicing for bug fixes.
* **Cons:** Doubles Stage 3 Copilot session overhead and credit spend, still fails to cover Stage 5a/5b/5c convergence pushes (where tests and fixes are edited together), and does not address anti-weakening or feature/refactor invariants.
* **Decision:** Rejected as a mandatory workflow; single-pass Stage 3 with isolated `base-plus-tests` verification handles Stage 3 and all Stage 5 pushes uniformly.

### 3. Diff-coverage gating

* **Pros:** Cheap to compute alongside existing test runs.
* **Cons:** Executing a changed line does not prove any assertion checked its behavior; a test with zero assertions can achieve 100% diff coverage while passing identically on `base`.
* **Decision:** Rejected as a substitute for red→green validity and anti-weakening checks.

### 4. Author runner only vs. CI only vs. shared `fabrica verify-tests` subcommand

* **Pros of author-runner-only:** Fast local feedback inside `limits.max_local_fix_attempts` before pushing noisy commits.
* **Pros of CI-only:** Runs identically for human PRs and autonomous agent PRs, visible in GitHub status checks.
* **Decision:** Implement the gate in a shared `fabrica verify-tests` subcommand invoked by the author runner before push (when configured) and optionally in CI for human and agent PRs alike, while keeping Stage 4 reviewer hosts strictly read-only.

### 5. LLM-only Stage 4 reviewer heuristics

* **Pros:** Zero execution overhead; can judge semantic relevance and edge-case quality.
* **Cons:** Non-deterministic; reviewers cannot reliably simulate compilation, test filters, or subtle assertion behavior by reading a diff alone.
* **Decision:** Treated as complementary. This gate supplies deterministic red/green and suite-integrity evidence; Stage 4 peer review owns semantic relevance.

## Consequences

### Positive

* Closes the vacuous-test loophole for bug fixes and catches silent test deletion, skip/ignore/focus injection, and zero-test filters deterministically before push.
* Preserves feature-worktree integrity (zero risk of pushing reverted production code on crash/`SIGTERM`) and preserves ADR 0003's read-only Stage 4 review boundary.
* Gives Stage 4 reviewers compact, SHA-pinned evidence in `## Validation` without guessing whether a test actually ran.
* Keeps existing adopters unaffected (`mode: off` by default) and prevents test-validity runs from distorting ADR 0007 `execution_baselines`.

### Negative and trade-offs

* Adds wall-clock time on non-exempt PRs for test listing, disposable base-worktree execution, and head flake reruns (mitigated by `sccache`, dedicated verification target cache, and `ignore_paths` skipping).
* Inline `#[cfg(test)]` splicing cannot cleanly isolate every Rust refactor where a test depends on newly added private helper signatures; those cases report `inconclusive_compile_error` rather than hard-failing features, requiring Stage 4 review judgment.
* Adopting repositories must configure structured report output (`junit_xml` or supported JSON format) for each suite before enabling `advisory` or `enforce`.

## Follow-up decisions

The following implementation issues should be filed with `needs-triage` after this ADR is merged:

1. **Contract & pure verification engine (`fabrica-core`):** Add `checks.test_validity` config schema, `ChangeClass`, `DeclaredTestRef`, `ReadinessOutput.change_class`, `ImplementationOutput.regression_tests`/`intentional_test_removals`, structured report parsers (JUnit XML, `cargo_libtest_json`, `vitest_json`, `pytest_json`, `go_test_json`), test-ID allowlist validator, anti-weakening diff scanner, Rust `#[cfg(test)]` splicer, `CommandSource::TestValidity`, `events::TEST_VALIDITY_*`, and PR `## Validation` Markdown renderer.
2. **Disposable verification worktrees (`fabrica-git`):** Implement `VerificationWorktreePort` with per-agent namespacing, owner/PID metadata, RAII teardown, `merge-base` resolution, and dedicated/inline test overlay materialization.
3. **Runner orchestration, CLI, and negative-control fixtures (`fabrica-agent`, `fabrica-runner`, `fabrica-telemetry`):** Implement `SystemTestValidityRunner` (argv-only `setsid` execution), Stage 3/5 orchestration and `limits.max_local_fix_attempts` feedback loop, Stage 7 `bug` label on `"bug"` follow-ups, `fabrica verify-tests` subcommand, `fabrica doctor` validation, `fabrica-telemetry` `execution_baselines` exclusion for `source: "test_validity"`, and the six mandatory negative-control ("fail on purpose") test fixtures.
4. **Generalize `checks.*` gate configuration (Issue #21):** Reuse ADR 0010's `mode: off | advisory | enforce`, `timeout_seconds`, and `ignore_paths` / `watch_paths` schema when adding broader pluggable check gates.
