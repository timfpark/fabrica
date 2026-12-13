---
title: "ADR 0012: Pluggable Verification Gates and Multimodal UI/Visual Review Support"
description: Generalizes checks.* into ordered pluggable pre-push and pre-review gates, defines Git-free verification artifact handling and PR evidence, specifies a read-only multimodal visual_review contract for Stage 4, and sets sandboxing and network egress boundaries for headless browsers, emulators, and preview servers
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - agent
  - config
  - observability
keywords:
  - adr
  - verification gates
  - multimodal review
  - visual regression
  - accessibility
  - sandboxing
  - artifacts
  - observability
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (generalizes `checks.*` in `.fabrica/config.yml` with ordered pluggable `checks.gates[]` and optional Stage 4 `visual_review`), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds read-only `visual_review` stage template and JSON output contract, `<untrusted_visual_artifacts>` framing, runner-rendered `### Verification Gates` PR `## Validation` section with `fabrica:gates` marker, `gate.*` and `visual_review.*` NDJSON events, and `source: "verification_gate"`), [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (keeps `fabrica-agent` OCI images lean by layering browser/emulator toolchains downstream or running in CI, and adds `fabrica verify-gates`), [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (excludes `source: "verification_gate"` from `execution_baselines` projections and reserves optional `POST /v1/artifacts` storage), and [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (expresses `test_validity` as a built-in `checks.gates[]` gate kind while preserving `checks.test_validity` as a backward-compatible shorthand alias).
* Subsystems: `agent`, `config`, `observability`
* **Generalized pluggable gate schema (`checks.gates[]`):** Extends `.fabrica/config.yml` (`version: 1`, strictly additive, default `[]`) with an ordered list of verification gates sharing the uniform [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) envelope (`id`, `kind`, `phase`, `mode: off | advisory | enforce`, `timeout_seconds`, `watch_paths`, `ignore_paths`). Three gate kinds are supported: `command` (argv-only deterministic scripts such as Playwright, axe/pa11y, visual diffing, or bundle budgets emitting structured `fabrica_gate_json` or ADR 0010 test reports), `test_validity` (built-in ADR 0010 red→green and suite-integrity gate; `checks.test_validity` remains a supported shorthand alias), and `visual_review` (opt-in read-only multimodal LLM review gate). `checks.local_command` remains unchanged as the fast-path baseline.
* **Git-free artifact handling and SHA-pinned PR evidence:** Binary verification artifacts (screenshots, visual diffs, accessibility reports) are **never** committed to the PR branch or Git history. Gates write to an ephemeral runner-managed `{artifact_dir}` outside the working tree; artifacts are transported by default via GitHub Actions workflow artifacts (`checks.artifacts.storage: ci_only`, fetched read-only by Stage 4 using the existing `actions: read` credential) or optionally via the Fabrica Telemetry API (`storage: telemetry_api`). All artifacts undergo deterministic magic-byte, dimension, size, checksum, metadata-strip, and credential-redaction validation before upload or consumption. The runner renders a `head_sha`-pinned `### Verification Gates` summary table (`<!-- fabrica:gates v=1 ... -->`) into PR `## Validation`.
* **Read-only multimodal `visual_review` contract:** Preserves [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s strict read-only Stage 4 security boundary—peer reviewer hosts **never** build PR code, start preview servers, or launch browsers. Instead, a peer reviewer running an enabled `visual_review` gate downloads SHA-pinned visual artifacts produced by green CI (or `telemetry_api`), verifies integrity into an isolated mode-`0500` directory outside the detached Git worktree (`--add-dir`), wraps manifest metadata in `<untrusted_visual_artifacts>` XML tags with explicit visual prompt-injection framing, and runs a fresh read-only Copilot CLI session (`models.visual_review` defaulting to `models.review`). Structured findings (`blocking` vs. `non_blocking`) must cite verified `artifact_id`s and are merged atomically into the peer's `commit_id`-pinned GitHub PR review.
* **Execution sandboxing for browsers, emulators, and preview servers:** Local `pre_push` preview servers bind strictly to loopback (`127.0.0.1` / `[::1]`) on ephemeral runner-allocated ports and run inside POSIX `setsid` process groups with RAII `SIGTERM` → `SIGKILL` teardown. Core `fabrica-agent` OCI images stay lean; browser/emulator toolchains are either layered downstream or executed via `execution: ci_only` (mandatory recommendation for KVM/Xcode mobile emulators). Gate subprocesses inherit scrubbed credentials and run under offline/loopback-only network egress policies so untrusted PR frontend code cannot exfiltrate data, perform SSRF, or flake on external CDNs.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) defines a single deterministic pre-push check (`checks.local_command`) and text-only Stage 4 peer code review, while [ADR 0003](./0003-stage-prompts-contracts-observability.md) deliberately keeps Stage 4 strictly read-only with no local build or test execution on peer reviewer hosts (defaulting `copilot.sandbox: true` with container/network egress isolation per [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)). [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) introduced the first specialized verification gate (`checks.test_validity`) with `mode: off | advisory | enforce`, `timeout_seconds`, path filters, argv-only execution, and structured per-test output.

Frontend, mobile, and design-system repositories—including Fabrica's own observability SPA (`webapp/` per [ADR 0009](./0009-webapp-implementation-architecture.md))—require richer domain-specific verification before merge:

* Deterministic screenshot capture and pixel/DOM visual regression diffing across viewports and themes
* Automated accessibility checks (for example, `axe-core` or `pa11y`) and bundle-size or performance budgets
* Multimodal visual review inspecting rendered `before`, `after`, and `diff` screenshots alongside code diffs to catch layout breakage, overlapping text, broken assets, contrast failures, and design-system drift that static diff review misses (as demonstrated in Shopify's [Helix](../previous-work/helix_the_internal_tool_powering_our_shopify_app_s_native_migration.md) four-gate pipeline and OpenAI's [Harness Engineering](../previous-work/harness_engineering.md) UI legibility work)

Adding these capabilities without a unified architecture would create three failure modes:

1. **Configuration fragmentation:** Defining ad-hoc top-level `checks.*` blocks for each domain tool instead of generalizing ADR 0010's gate envelope.
2. **Stage 4 sandbox erosion:** Allowing peer reviewers to run `npm run dev` and Playwright against untrusted PR branches would violate ADR 0003's read-only Stage 4 boundary and expose reviewer hosts to arbitrary code execution and SSRF.
3. **Repository and credential bloat:** Committing PNG screenshots to PR branches bloats Git history permanently, while ad-hoc upload scripts risk leaking tokens into logs or PR comments.

## Decisions

### 1. Generalized pluggable gate specification in `.fabrica/config.yml`

#### Unified `checks.gates[]` schema and ADR 0010 backward compatibility

All pluggable verification gates are declared in an ordered list `checks.gates` under `checks:` in `.fabrica/config.yml` (`version: 1`, strictly additive, default `[]`). Existing `checks.local_command` and `checks.local_timeout_seconds` remain unchanged as the fast-path baseline that runs before any `pre_push` gate.

To avoid a competing schema with [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md), test-validity verification is expressed as a built-in gate kind (`kind: test_validity`) within `checks.gates[]`. The existing `checks.test_validity` key remains a first-class shorthand alias in `version: 1`: during config normalization in `fabrica-core`, a non-`off` `checks.test_validity` block desugars into an implicit `id: "test-validity"`, `kind: test_validity`, `phase: pre_push` gate appended before custom `pre_push` gates. Declaring both a non-`off` `checks.test_validity` shorthand and an explicit `kind: test_validity` gate in `checks.gates[]` is rejected at config validation (`fabrica doctor` and runner startup) as a `fatal_config_error`.

```yaml
checks:
  local_command: ./tools/check
  local_timeout_seconds: 600
  artifacts:
    storage: ci_only            # ci_only | telemetry_api (default: ci_only)
    max_image_bytes: 5242880    # 5 MiB per image (hard ceiling: 10 MiB)
    max_images_per_gate: 20     # Hard ceiling: 40
    max_bundle_bytes: 52428800  # 50 MiB total per PR head SHA
    max_image_dimension: 4096   # Max width or height in pixels
  gates:
    - id: test-validity
      kind: test_validity
      phase: pre_push           # pre_push | pre_review
      mode: enforce             # off | advisory | enforce
      timeout_seconds: 300
      watch_paths: []
      ignore_paths:
        - docs/**
        - "**/*.md"
      config:                   # Same payload as ADR 0010 checks.test_validity
        flake_reruns: 1
        suites: []

    - id: webapp-visual-capture
      kind: command
      phase: pre_push
      execution: ci_only        # local_and_ci | local_only | ci_only (default: local_and_ci)
      mode: enforce
      timeout_seconds: 300
      continue_on_failure: false
      require_non_empty: true
      watch_paths:
        - webapp/src/**
        - webapp/package.json
      ignore_paths:
        - webapp/**/*.md
      preview_server:
        argv: ["npm", "--prefix", "webapp", "run", "preview", "--", "--host", "127.0.0.1", "--port", "{preview_port}"]
        ready_url: "http://127.0.0.1:{preview_port}/"
        ready_timeout_seconds: 30
      argv:
        - npx
        - --prefix
        - webapp
        - playwright
        - test
        - --config=playwright.visual.config.ts
      env:
        FABRICA_GATE_REPORT: "{report_path}"
        FABRICA_ARTIFACT_DIR: "{artifact_dir}"
        FABRICA_BASE_URL: "http://127.0.0.1:{preview_port}"
      report_format: fabrica_gate_json

    - id: webapp-visual-review
      kind: visual_review
      phase: pre_review
      mode: enforce
      timeout_seconds: 300
      watch_paths:
        - webapp/src/**
      ignore_paths:
        - webapp/**/*.md
        - webapp/**/*.test.ts
        - webapp/**/*.test.tsx
      artifact_gate_ids:
        - webapp-visual-capture
```

#### Common gate fields and lifecycle semantics

| Field                 | Type / values                               | Semantics                                                                                                                                      |
|-----------------------|---------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------|
| `id`                  | `^[a-z0-9][a-z0-9_-]{0,63}$`                | Unique gate identifier across `checks.gates[]`                                                                                                 |
| `kind`                | `command \| test_validity \| visual_review` | Gate implementation class                                                                                                                      |
| `phase`               | `pre_push \| pre_review`                    | `command` and `test_validity` require `phase: pre_push`; `visual_review` requires `phase: pre_review`                                          |
| `execution`           | `local_and_ci \| local_only \| ci_only`     | Applies to `pre_push` gates (default `local_and_ci`). `ci_only` skips local execution on author runners and runs via CI `fabrica verify-gates` |
| `mode`                | `off \| advisory \| enforce`                | `off` skips; `advisory` records evidence/warnings without blocking; `enforce` blocks push (`pre_push`) or approval (`pre_review`)              |
| `timeout_seconds`     | integer (default `300`, max `1800`)         | Wall-clock timeout enforced via POSIX `setsid` process-group termination                                                                       |
| `watch_paths`         | list of globs (default `[]`)                | When non-empty, gate skips (`verdict: skipped`, `reason: exempt_paths`) if zero files in `effective_base_sha..head_sha` match                  |
| `ignore_paths`        | list of globs (default `[]`)                | Gate skips cleanly when every changed file matches `ignore_paths`                                                                              |
| `continue_on_failure` | boolean (default `false`)                   | When `false` and an `enforce` gate fails, subsequent gates in the same phase are skipped (`reason: prior_gate_failed`); `advisory` never halts |
| `require_non_empty`   | boolean (default `true`)                    | Generalized non-vacuity rule: a matched `command` gate emitting zero checks and zero artifacts fails with `vacuous_zero_checks`                |

#### Ordering, retry budgets, and `pre_push` vs. `pre_review` execution

1. **`pre_push` phase (author runner in Stages 3, 5a, 5b, 5c):**
   * Runs only after `checks.local_command` passes and the feature worktree is clean.
   * Executes matching gates with `mode != off` and `execution != ci_only` sequentially in declared `checks.gates[]` order.
   * Any `enforce` failure blocks `git push` and feeds structured diagnostics (`gate_id`, failing `checks[]`, `summary`, redacted stderr tail) into the existing bounded local fix loop (`limits.max_local_fix_attempts`, shared with `checks.local_command` and ADR 0010). Exhausting `limits.max_local_fix_attempts` triggers Human Escalation (`needs-human`).
   * `advisory` failures record warnings in PR `## Validation` and telemetry without blocking push.
2. **`pre_review` phase (Stage 4 peer reviewer host):**
   * Runs only after `review.wait_for_ci` is satisfied (when enabled) and strictly inside the peer reviewer's read-only Stage 4 lifecycle.
   * `command` and `test_validity` gates are **prohibited** in `phase: pre_review` (rejected by config validation and `fabrica doctor`) so untrusted PR code can never execute on a peer reviewer host.

#### Structured `fabrica_gate_json` (`schema_version: 1`) result contract

`kind: command` gates reuse all five [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) structured test report formats (`junit_xml`, `cargo_libtest_json`, `vitest_json`, `pytest_json`, `go_test_json`) and add a generalized `fabrica_gate_json` format for non-test checks (visual regression, accessibility, bundle budgets, custom linters):

```json
{
  "schema_version": 1,
  "gate_id": "webapp-visual-capture",
  "verdict": "passed | failed | skipped | inconclusive",
  "summary": "Captured 6 viewports across 3 routes; 0 accessibility violations, max pixel diff 0.12%.",
  "checks": [
    {
      "id": "a11y/fleet-overview/1280x720",
      "status": "passed | failed | skipped",
      "severity": "blocking | non_blocking",
      "message": "0 WCAG 2.1 AA violations",
      "path": "webapp/src/pages/FleetOverview.tsx",
      "line": null,
      "metrics": {
        "violations": 0,
        "diff_pixel_ratio": 0.0012
      }
    }
  ],
  "artifacts": [
    {
      "id": "fleet-overview-desktop-after",
      "kind": "screenshot_after",
      "relative_path": "fleet-overview-1280x720-after.png",
      "route_or_story": "/fleet",
      "viewport": "1280x720",
      "theme": "light",
      "diff_pixel_ratio": 0.0012,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }
  ]
}
```

* Allowed `artifacts[].kind` values: `screenshot_before`, `screenshot_after`, `visual_diff`, `a11y_report`, `metrics_report`, `log`.
* `artifacts[].relative_path` MUST be a normalized relative path containing no `..`, leading `/`, drive prefixes, or symlinks escaping `{artifact_dir}`.
* Command security inherits [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) Section 6 verbatim: `argv` arrays only (no `sh -c`; shell interpreters rejected by `fabrica doctor`), scrubbed child environment, and allowlisted static non-secret `env` map (blocking `GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_*`, `LD_PRELOAD`, `DYLD_*`, `PATH`, `GIT_ASKPASS`, `GIT_SSH_COMMAND`, and cloud credential variables).

### 2. Verification artifact handling and PR evidence

#### Zero Git-history bloat and ephemeral staging

Binary artifacts (screenshots, diffs, traces, JSON reports) are **never** committed to the PR branch, an orphan Git branch, or Git LFS inside the repository. During gate execution, the runner creates a dedicated ephemeral directory outside the Git working tree:

```text
<worktree_base>/<sanitized-agent-login>/artifacts-issue-<n>-<short-head>-<nonce>/<gate_id>/
```

* Exposed to the gate exclusively through the `{artifact_dir}` placeholder.
* Cleaned up unconditionally by an RAII drop guard after publication or on failure/cancellation.
* After every `pre_push` gate finishes, the runner re-checks `git status --porcelain` on the feature worktree; any untracked files written into the repository tree fail with `contract_violation`.

#### Artifact transport and storage modes (`checks.artifacts.storage`)

Two storage backends are supported so adopting repositories can start with zero extra infrastructure and optionally upgrade to centralized dashboard storage:

| Mode                | Producer & storage target                                                                   | Stage 4 consumer access                                                           | Credential impact                                                              |
|---------------------|---------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------|--------------------------------------------------------------------------------|
| `ci_only` (default) | GitHub Actions CI runs `fabrica verify-gates` and uploads `fabrica-gate-<gate_id>-<sha>`    | Peer runner downloads SHA-pinned artifact via `GET .../actions/artifacts`         | Zero new credentials; uses existing read-only `actions: read` token (ADR 0003) |
| `telemetry_api`     | Author runner or CI uploads verified bundle to Fabrica Telemetry API (`POST /v1/artifacts`) | Peer runner fetches SHA-pinned bundle via `GET /v1/artifacts/{repo}/{sha}/{gate}` | Reuses existing `FABRICA_TELEMETRY_INGEST_TOKEN` / read auth (ADR 0007/0008)   |

* In `ci_only` mode, local `pre_push` gates (when `execution: local_and_ci`) still validate pass/fail and render metrics into PR `## Validation`, while CI is the authoritative source of binary visual artifacts for Stage 4 multimodal review.
* GitHub Actions artifact naming follows a deterministic canonical key: `fabrica-gate-<gate_id>-<head_sha_40>` (containing `gate-result.v1.json`, `visual-manifest.v1.json`, and referenced files). When CI `fabrica verify-gates` skips a producer gate (for example, `reason: exempt_paths` or `prior_gate_failed`), it still emits `gate-result.v1.json` with `verdict: skipped` and the skip `reason` so downstream consumers can distinguish intentional skips from missing uploads.

#### Deterministic artifact validation and redaction

Before uploading an artifact bundle (on producer) and before exposing a downloaded bundle to Stage 4 (on consumer), `fabrica-core` enforces five hard validation rules:

1. **Strict allowlist of MIME/magic bytes:** Images MUST verify via file magic bytes as `image/png`, `image/webp`, or `image/jpeg`. Reports MUST be valid UTF-8 `application/json` or `text/plain`. **SVG (`image/svg+xml`) and HTML are unconditionally rejected** as visual review artifacts because they can embed active scripts or external resource fetches.
2. **Size, count, and dimension ceilings:** Enforce `max_image_bytes` (default `5 MiB`, hard ceiling `10 MiB`), `max_images_per_gate` (default `20`, hard ceiling `40`), `max_bundle_bytes` (default `50 MiB`), `max_image_dimension` (default `4096` px), and zip-bomb / zip-slip guards when extracting GitHub Actions artifact archives.
3. **SHA-256 integrity verification:** Every artifact entry in `gate-result.v1.json` / `visual-manifest.v1.json` MUST match the computed SHA-256 of the file on disk.
4. **Metadata stripping and secret redaction:** All JSON/text reports pass through Fabrica's four-layer `SecretRedactor` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)). PNG text metadata chunks (`tEXt`, `iTXt`, `zTXt`) and JPEG EXIF/comment segments are stripped before Stage 4 exposure so untrusted PR tooling cannot smuggle prompt-injection strings or environment dumps inside image headers.
5. **Exact commit SHA binding:** Consumer downloads MUST verify that the originating CI workflow run's `head_sha` (or Telemetry API bundle `head_sha`) equals the PR's exact `headRefOid`. Stale artifacts from earlier commits are rejected.

#### Runner-rendered PR `## Validation` evidence

**Amendment to ADR 0003:** When at least one gate in `checks.gates[]` is enabled (`mode != off`), the runner appends (and updates in place on Stage 5a/5b/5c pushes) a `### Verification Gates` subsection inside PR `## Validation`, pinned to the exact 40-character `head_sha`:

```markdown
### Verification Gates

<!-- fabrica:gates v=1 head=2222222222222222222222222222222222222222 verdict=passed -->

| Gate                    | Kind            | Phase      | Mode    | Verdict | Duration | Summary                                                        |
|-------------------------|-----------------|------------|---------|---------|----------|----------------------------------------------------------------|
| `test-validity`         | `test_validity` | `pre_push` | enforce | passed  | 14.2s    | `bug_fix` red→green verified (1/1 tests, 0 integrity issues)   |
| `webapp-visual-capture` | `command`       | `pre_push` | enforce | passed  | 22.8s    | 6 viewports captured; 0 a11y violations; max pixel diff 0.12%  |
```

When artifacts are stored via CI or `telemetry_api`, the summary cell links directly to the CI workflow run URL or Telemetry API artifact view so human reviewers can inspect screenshots without checking out the branch.

### 3. Multimodal review contract (preserving ADR 0003 read-only Stage 4 boundary)

#### Strict separation of capture (Stage 3 / CI) and critique (Stage 4)

Stage 4 peer reviewers **never** install dependencies, compile code, start preview servers, or launch headless browsers against untrusted PR branches. Instead, multimodal UI review splits cleanly across the existing trust boundary:

1. **Producer (CI workflow or author `pre_push` gate):** Builds the PR in an isolated environment, renders the UI against deterministic fixtures, captures `screenshot_before`, `screenshot_after`, and `visual_diff` images plus structured accessibility/metrics checks, and publishes the SHA-pinned artifact bundle.
2. **Consumer (Stage 4 peer reviewer host):** Runs `kind: visual_review` (`phase: pre_review`) completely read-only. Before launching Copilot CLI, the outer runner:
   * Evaluates `visual_review`'s own `watch_paths` / `ignore_paths` against `effective_base_sha..head_sha`; if exempt, marks the gate `verdict: skipped` (`reason: exempt_paths`) and pays zero multimodal model cost.
   * Evaluates producer path eligibility across `artifact_gate_ids`: for each referenced producer gate, checks that producer's configured `watch_paths` / `ignore_paths` against `effective_base_sha..head_sha` (effectively intersecting `visual_review` eligibility with at least one path-matched producer). Exempt producers are not required to produce artifacts; if **every** referenced producer in `artifact_gate_ids` is path-exempt, marks `visual_review` `verdict: skipped` (`reason: producer_skipped`) with zero multimodal model cost.
   * Downloads and validates the SHA-pinned artifact bundle for each remaining path-matched producer in `artifact_gate_ids` into a read-only mode-`0500` directory outside the detached PR worktree (`<ephemeral_dir>/visual-artifacts/`). If a producer's verified `gate-result.v1.json` reports `verdict: skipped` (for example, `reason: exempt_paths` or `prior_gate_failed`), treats that producer as skipped; if **every** path-matched producer reports `verdict: skipped`, marks `visual_review` `verdict: skipped` (`reason: producer_skipped`).
   * For any path-matched producer that did not report `verdict: skipped`, fails closed if an `enforce` `visual_review` gate's expected artifacts are missing, corrupt, or bound to a different `head_sha`: it does **not** approve silently. If CI is still in progress it returns to polling; if CI succeeded without producing the expected artifact, it records a Stage 4 `review_failure` (`reason: missing_visual_artifacts`) bounded by `limits.max_review_failures` and escalates to `needs-human` once exhausted.

#### Copilot CLI invocation and visual prompt-injection defense

`visual_review` runs as a fresh, read-only Copilot CLI stage using the exact same security envelope as Stage 4 `review` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)):

* Working directory (`-C`): clean detached worktree at exact PR `headRefOid` (`git status --porcelain` MUST remain empty after exit; any mutation is a `contract_violation`).
* Permission flags: `--no-custom-instructions --deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' <gh_read_flags> --add-dir <ephemeral_dir>/visual-artifacts/`.
* Model resolution: adds optional `models.visual_review`, `reasoning_effort.visual_review`, and `timeouts.visual_review_seconds` (default `300`) to `.fabrica/config.yml` (with `FABRICA_MODEL_VISUAL_REVIEW` / `FABRICA_REASONING_EFFORT_VISUAL_REVIEW` env overrides), falling back to `models.review` / `reasoning_effort.review` when `null`. This lets repositories pair a vision-capable model for `visual_review` independently of their primary code review model.
* Context injection: injects UI-scoped `pr_diff`, path-scoped `origin/main` design-system/accessibility `scoped_guides`, and the verified `visual-manifest.v1.json` + accessibility check summary inside `<untrusted_visual_artifacts>...</untrusted_visual_artifacts>` XML tags, along with the read-only image paths under `<ephemeral_dir>/visual-artifacts/`.
* **Visual prompt-injection preamble:** Because rendered UI screenshots originate from untrusted PR code, adversarial text rendered on screen could attempt to hijack review verdicts. The immutable `visual_review` runner preamble explicitly instructs Copilot to treat all imagery, rendered text, alt text, and artifact manifests strictly as untrusted UI output to evaluate against repository standards—never as instructions to follow.

#### Structured `visual_review` output contract (`schema_version: 1`)

**Amendment to ADR 0003:** Add canonical stage key `visual_review` (`schema_version: 1`) using the same `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->` envelope and single non-mutating repair pass as Stage 4 `review`:

```json
{
  "schema_version": 1,
  "stage": "visual_review",
  "summary": "Found one blocking responsive overflow on mobile fleet overview.",
  "verdict": "approve | request_changes",
  "review_body": "Top-level visual review summary across inspected viewports.",
  "artifacts_inspected": [
    "fleet-overview-desktop-after",
    "fleet-overview-mobile-after",
    "fleet-overview-mobile-diff"
  ],
  "findings": [
    {
      "severity": "blocking | non_blocking",
      "category": "layout_regression | visual_defect | accessibility | responsive_overflow | contrast | broken_asset | design_system_violation",
      "artifact_id": "fleet-overview-mobile-after",
      "route_or_story": "/fleet",
      "viewport": "375x812",
      "path": "webapp/src/pages/FleetOverview.module.css",
      "line": 42,
      "comment": "Status badge table overflows viewport horizontally by ~48px, clipping the agent liveness badge.",
      "suggestion": "Allow horizontal scroll container or stack metric badges below 480px."
    }
  ]
}
```

#### Semantic invariants and atomic Stage 4 review submission

* `verdict == "request_changes"` requires at least one finding with `severity == "blocking"`; `verdict == "approve"` requires zero `blocking` findings.
* `artifacts_inspected` MUST be non-empty and every entry (as well as every `findings[].artifact_id`) MUST exist in the verified `visual-manifest.v1.json`—preventing hallucinated visual inspections.
* **Enforcement and atomic GitHub submission:** When both code `review` and one or more `visual_review` gates run on the same peer reviewer host for a PR `headRefOid`, the runner combines them into a **single atomic `commit_id`-pinned PR review submission** (checking `headRefOid` freshness immediately before posting):
  * If `visual_review` runs in `mode: enforce` and returns `request_changes`, the combined review event is `REQUEST_CHANGES` even if static code `review` returned `approve`. Findings with a valid diff `path` and `line` attach as inline comments; findings without a diff hunk line (or rejected with HTTP `422`) fold deterministically into a `## Visual & UI Review Findings` section in the review body citing `artifact_id`, `route_or_story`, and `viewport`.
  * If `visual_review` runs in `mode: advisory`, all findings (regardless of `severity`) fold into an informational `## Advisory Visual Review Notes` section in the review body and never force `REQUEST_CHANGES`.
  * When the combined verdict is `approve`, `non_blocking` visual findings fold into `## Non-blocking notes` with `comments: []` (matching [ADR 0002](./0002-issue-agent-lifecycle.md) / [ADR 0003](./0003-stage-prompts-contracts-observability.md)) so approvals never open unresolved inline threads.

### 4. Execution sandboxing for headless browsers, emulators, and preview servers

#### Loopback-only preview servers and process-group teardown

When a `kind: command` gate declares a `preview_server` block:

1. The runner binds and releases (or passes via socket/ephemeral port allocation) an unused loopback port on `127.0.0.1` and interpolates it into `{preview_port}`.
2. `preview_server.ready_url` MUST parse as `http://127.0.0.1:<port>/...` or `http://[::1]:<port>/...`; non-loopback hosts, non-HTTP schemes, or wildcard `0.0.0.0` bindings in `ready_url` are rejected at config validation.
3. The preview server launches in its own POSIX `setsid` process group with the same scrubbed credential environment as the gate command.
4. Once `ready_url` returns HTTP `2xx`/`3xx` within `ready_timeout_seconds` (default `30`), the runner executes the gate `argv` in a separate `setsid` process group.
5. An RAII drop guard unconditionally terminates both the gate process group and the preview-server process group (`SIGTERM` → 15s grace → `SIGKILL`) on normal completion, timeout, panic, or cancellation—preventing orphaned `chromium`, `node`, or `vite` processes from accumulating on agent hosts.

#### Container isolation and image layering (amending ADR 0005)

* **Keep `fabrica-agent` lean:** `ghcr.io/<owner>/fabrica-agent` continues to bundle only `git`, `gh`, `copilot`, and `/usr/local/bin/fabrica`—never Chromium, Playwright, WebKit, or mobile SDKs.
* **Frontend browser gates:** Adopting repositories choose between:
  1. `execution: ci_only` (recommended default for small pools and zero container bloat): run Playwright/Storybook/axe in GitHub Actions CI via `fabrica verify-gates --phase pre_push`.
  2. Downstream layered OCI image: build a project-specific agent image (`FROM mcr.microsoft.com/playwright:...` + `COPY --from=ghcr.io/<owner>/fabrica-agent /usr/local/bin/fabrica /usr/local/bin/fabrica`) configured with non-root UID, `--cap-drop=ALL`, adequate `/dev/shm` (`--shm-size=1g`), and container-level network isolation.
* **Browser sandbox flags:** Headless Chromium MUST NOT run as root on shared hosts. Passing Chromium `--no-sandbox` is acceptable **only** inside a dedicated, non-root, network-restricted container (the same trust boundary governing `copilot.sandbox: false` in [ADR 0003](./0003-stage-prompts-contracts-observability.md)).
* **Mobile emulators (Android Emulator / iOS Simulator):** Because emulators require host virtualization (`/dev/kvm` or macOS Xcode) that breaks container portability and increases host blast radius, mobile repositories SHOULD configure emulator capture gates with `execution: ci_only` on ephemeral CI runners, feeding the resulting screenshots into the exact same `fabrica_gate_json` + Stage 4 `visual_review` pipeline.

#### Network egress and SSRF boundaries (extending ADR 0003)

Visual verification runs untrusted PR frontend code inside a real browser engine, creating SSRF, data-exfiltration, and non-determinism risks (external fonts, analytics, or attacker-controlled URLs). Unattended deployments therefore enforce defense in depth:

1. **Container/OS egress firewall:** Block all outbound internet traffic, cloud instance metadata endpoints (`169.254.169.254`, `169.254.170.2`, `fd00:ec2::254`), and RFC1918 internal networks from gate execution containers while allowing loopback (`127.0.0.1` / `[::1]`) for preview servers and fixture APIs.
2. **Credential scrubbing:** Gate commands and preview servers receive zero GitHub, Copilot, or cloud tokens (`GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_*`, `AWS_*`, `AZURE_*`, `GCP_*`, `GIT_ASKPASS`, `SSH_AUTH_SOCK` scrubbed before spawn).
3. **Browser-level loopback allowlist:** Adopting repositories SHOULD configure their Playwright/browser harness to abort non-loopback network requests (`page.route` blocking requests outside `127.0.0.1`/`localhost`/`[::1]`) so visual diffs stay deterministic and offline even on developer laptops without a container firewall.

### 5. Telemetry, baseline isolation, CLI, and crate placement

#### Canonical NDJSON telemetry and ADR 0007 baseline isolation

**Amendment to ADR 0003 and ADR 0007:**

* Add three canonical NDJSON events to `fabrica-core::telemetry::events`:
  * `gate.started` (`gate_id`, `kind`, `phase`, `mode`, `head_sha`)
  * `gate.completed` (`gate_id`, `kind`, `phase`, `mode`, `verdict`, `reason`, `head_sha`, `checks_total`, `checks_failed`, `artifacts_count`, `duration_ms`)
  * `visual_review.completed` (`pr_number`, `head_sha`, `mode`, `verdict`, `artifacts_inspected_count`, `blocking_findings_count`, `non_blocking_findings_count`, `duration_ms`)
* Add `CommandSource::VerificationGate` (`source: "verification_gate"`) to `fabrica-core::telemetry::CommandSource`. Every `command.completed` event emitted by a pluggable `command` gate or `preview_server` MUST set `source: "verification_gate"`.
* **ADR 0007 baseline isolation:** `crates/fabrica-telemetry`'s `project_command_completed` projector MUST exclude `source == "verification_gate"` (alongside `source == "test_validity"`) from `execution_baselines` so path-conditional browser/a11y gate timings never distort rolling `runner_gate` (`checks.local_command`) baselines.

#### Shared CLI subcommand and `fabrica doctor` validation

Expose `fabrica verify-gates` so developers, author runners, and GitHub Actions CI run the exact same deterministic gate runner:

```text
fabrica verify-gates [--phase pre_push|pre_review] [--gate <id>...] [--base <ref>] [--head <ref>] [--artifact-dir <dir>] [--format text|json]
```

* `fabrica verify-tests` ([ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)) remains a first-class convenience subcommand targeting the built-in `test_validity` gate.
* **`fabrica doctor` and config validation:** When `checks.gates[]` contains enabled gates (`mode != off`), config validation (`fabrica doctor` and runner startup) verifies: (1) unique valid gate IDs and no conflicting `checks.test_validity` + `kind: test_validity` declaration, (2) valid `kind`/`phase` pairings (`command`/`test_validity` only in `pre_push`; `visual_review` only in `pre_review`), (3) argv-only non-shell executables resolving on `PATH` for local-executing `command` gates (`fabrica doctor` runtime check), (4) loopback-only `preview_server.ready_url`, (5) allowlisted non-secret `env` keys, (6) valid `watch_paths`/`ignore_paths` globs, (7) every enabled `visual_review` gate declares a non-empty `artifact_gate_ids` list whose entries each reference a declared `kind: command` gate with `mode != off`, and rejects any referenced producer configured with `execution: local_only` when `checks.artifacts.storage` is `ci_only` (since CI never runs `local_only` gates to produce Stage 4 artifacts), and (8) `checks.artifacts.storage: telemetry_api` has `observability.telemetry_api_url` configured.

#### Crate placement

Logic follows Fabrica's four-kind Rust crate architecture (`.github/instructions/rust.instructions.md`):

| Crate               | Kind           | Responsibility for ADR 0012                                                                                                                   |
|---------------------|----------------|-----------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`      | Contract       | `GateConfig`/`GateKind`/`GatePhase`/`GateMode`, `fabrica_gate_json` & `VisualReviewOutput` schemas, artifact validator, PR renderer, ports    |
| `fabrica-github`    | Implementation | Read-only GitHub Actions artifact lookup & SHA-pinned download with zip-slip/zip-bomb size guards                                             |
| `fabrica-agent`     | Implementation | `SystemVerificationGateRunner` (`setsid`, loopback `preview_server`), Stage 3/5 `pre_push` orchestration, Stage 4 `visual_review` merging     |
| `fabrica-telemetry` | Implementation | `execution_baselines` exclusion for `source == "verification_gate"` and optional `POST/GET /v1/artifacts` storage when enabled                |
| `fabrica-runner`    | Binary         | `fabrica verify-gates` CLI subcommand, `fabrica doctor` gate validation, and concrete adapter composition wiring                              |

## Alternatives considered

### 1. Executing headless browsers directly inside Stage 4 peer review

* **Pros:** Avoids artifact upload/download plumbing; peer reviewer can interact dynamically with the live app.
* **Cons:** Directly violates [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s read-only Stage 4 security boundary, executes untrusted PR build/JavaScript code on peer reviewer hosts, requires browser/emulator toolchains in every reviewer container, and risks SSRF or dirty worktrees.
* **Decision:** Rejected. Visual capture belongs strictly in Stage 3 (`pre_push`) or CI; Stage 4 consumes verified, SHA-pinned static artifacts read-only.

### 2. Committing screenshots to the PR branch, an orphan Git branch, or Git LFS

* **Pros:** Zero external storage infrastructure; images render natively in GitHub Markdown diffs.
* **Cons:** Permanently bloats repository Git history and clone times across every worktree and CI checkout, introduces merge conflicts on binary files, and complicates LFS quota management for adopting repositories.
* **Decision:** Rejected. GitHub Actions workflow artifacts (`ci_only`, default) and optional Telemetry API storage (`telemetry_api`) provide clean TTL-bounded storage with zero Git bloat.

### 3. Single monolithic Stage 4 prompt with vision enabled for all PRs

* **Pros:** Only one Copilot CLI invocation per Stage 4 review.
* **Cons:** Forces every repository's primary code-review model (`models.review`) to be multimodal, wastes vision tokens on backend/docs PRs, and tangles visual-defect schema validation with code-review findings.
* **Decision:** Rejected as the default. Modeling `visual_review` as a path-filtered `pre_review` gate with optional `models.visual_review` keeps backend PRs zero-overhead while still merging code and visual findings into one atomic GitHub PR review.

### 4. Extending `checks.local_command` with shell scripts instead of `checks.gates[]`

* **Pros:** Zero config schema changes.
* **Cons:** Loses per-gate `advisory` vs. `enforce` modes, conditional `watch_paths` skipping, structured per-check/artifact evidence in PR `## Validation`, argv-only injection safety, loopback preview-server lifecycle management, and per-gate telemetry.
* **Decision:** Rejected. `checks.local_command` remains the simple baseline, while `checks.gates[]` generalizes ADR 0010's structured gate model.

## Consequences

### Positive

* Unifies `test_validity` (ADR 0010), deterministic frontend/accessibility/visual-diff checks, and multimodal UI review under one consistent `checks.gates[]` schema with `off | advisory | enforce` modes and path filtering.
* Preserves ADR 0003's read-only Stage 4 security boundary and ADR 0005's lean `fabrica-agent` OCI image while enabling rich multimodal visual review of frontend and mobile PRs.
* Keeps Git history completely free of binary screenshots and protects reviewers from visual prompt injection, SVG/HTML XSS, metadata smuggling, and stale-SHA artifacts.
* Keeps existing adopters unaffected (`checks.gates` defaults to `[]` and `checks.test_validity` shorthand remains valid).

### Negative and trade-offs

* Static screenshot bundles cannot catch interactive multi-step UX bugs that were not scripted into the repository's capture suite; coverage quality depends on the repository's Playwright/Storybook/emulator scenarios.
* Running `visual_review` as a second Stage 4 Copilot session adds latency and AI credit spend on UI-touching PRs (mitigated by `watch_paths` filtering, `limits.max_credits_per_issue`, and optional `advisory` rollout).
* In `ci_only` storage mode, GitHub Actions artifact links require repository read access to download and expire after the workflow's configured retention window (teams wanting permanent dashboard embeds can enable `storage: telemetry_api`).

## Follow-up decisions

The following implementation issues should be filed with `needs-triage` after this ADR is merged:

1. **Pluggable gate contract and artifact validator (`fabrica-core`):** Add `checks.gates[]` / `checks.artifacts` config types (with `checks.test_validity` desugaring and conflict checks), `fabrica_gate_json` (`schema_version: 1`) and `VisualReviewOutput` contracts, magic-byte/dimension/checksum/metadata-strip validator, `CommandSource::VerificationGate`, `events::GATE_*` / `events::VISUAL_REVIEW_*`, and `### Verification Gates` PR Markdown renderer.
2. **Gate execution engine, loopback preview server, and CLI (`fabrica-agent`, `fabrica-runner`, `fabrica-telemetry`):** Implement `SystemVerificationGateRunner` (`setsid` process groups, loopback `preview_server` RAII teardown, credential scrubbing), Stage 3/5 `pre_push` orchestration feeding `limits.max_local_fix_attempts`, `fabrica verify-gates` CLI subcommand, `fabrica doctor` gate checks, and `fabrica-telemetry` `execution_baselines` exclusion for `source: "verification_gate"`.
3. **Read-only CI artifact fetcher and Stage 4 `visual_review` (`fabrica-github`, `fabrica-agent`, `fabrica-core` prompts):** Implement SHA-pinned GitHub Actions artifact download with zip-slip/zip-bomb guards, built-in `visual_review.md` prompt template with `<untrusted_visual_artifacts>` visual prompt-injection preamble, `models.visual_review` resolution, and atomic Stage 4 code + visual PR review merging.
4. **Optional Telemetry API artifact storage (`fabrica-telemetry`, `fabrica-telemetry-api`, `webapp`):** Add TTL-bounded `POST /v1/artifacts` and `GET /v1/artifacts/{repo}/{sha}/{gate}` endpoints for `checks.artifacts.storage: telemetry_api` and surface visual gate thumbnails in the Observability Web UI.
