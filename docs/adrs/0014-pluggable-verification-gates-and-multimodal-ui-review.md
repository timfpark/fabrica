---
title: "ADR 0014: CI Visual Capture and Read-Only Multimodal UI Review"
description: Defines CI-only SHA-pinned visual screenshot capture, deterministic artifact and anti-weakening validation, and a thin read-only Stage 4 visual_review contract while deferring general checks.gates[] orchestration
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - agent
  - config
keywords:
  - adr
  - multimodal review
  - visual review
  - playwright
  - artifacts
  - sandboxing
estimated_reading_time: 10
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds optional read-only Stage 4 visual review configuration `review.visual` and `models.visual_review` to `.fabrica/config.yml` and the Stage 4 lifecycle) and [ADR 0003](./0003-stage-prompts-contracts-observability.md) (adds read-only `visual_review` stage template with `--attachment` image delivery, linked issue injection, `<untrusted_visual_artifacts>` framing, `visual_review` JSON output contract, `intentional_capture_removals` in Stages 3/5, and `visual_review.*` NDJSON events).
* Subsystems: `agent`, `config`
* **Strict separation of CI capture and Stage 4 critique:** Headless browsers run **exclusively in CI** (building on the webapp Playwright harness in Issue #124), keeping `ghcr.io/<owner>/fabrica-agent` lean and preserving [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s read-only Stage 4 security boundary—peer reviewer hosts never install dependencies, start preview servers, or execute untrusted PR code.
* **Git-free, commit-pinned CI capture with deterministic baselines and anti-weakening:** Screenshots and manifests are **never** committed to Git history or Git LFS (including Playwright snapshot baselines). The CI browser job explicitly checks out `github.event.pull_request.head.sha` (not `refs/pull/N/merge`), renders `effective_base_sha` using `effective_base_sha`'s own capture suite and `head_sha` using `head_sha`'s capture suite against the same deterministic fixtures in one job under a loopback-only browser network allowlist, and uploads `<artifact_name>-<head_sha_40>` without enforcing pixel-diff thresholds. Head capture coverage `(route_or_story, viewport, theme)` MUST be a superset of base coverage unless removals are explicitly declared in `intentional_capture_removals` (mirroring [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)'s `intentional_test_removals`) and persisted by the author runner in the PR body `## Validation` section for cross-host Stage 4 verification.
* **Cheap, deterministic artifact validation (zero new credentials):** Stage 4 fetches `<artifact_name>-<head_sha_40>` read-only using the existing `actions: read` credential and enforces magic-byte (`image/png`, `image/webp`, `image/jpeg`), SVG/HTML rejection, size/count/dimension ceilings, zip-slip/zip-bomb guards, SHA-256 checksum verification, PNG/JPEG metadata stripping, four-layer `SecretRedactor` scrubbing, exact `head_sha` binding, and capture-coverage superset checks before exposing files to Copilot CLI.
* **Thin read-only Stage 4 `visual_review` (`off | advisory | enforce`):** Adds an opt-in `review.visual` block (shipping first in `advisory` mode and promoting to `enforce` only after measuring false positives on real UI PRs) plus optional `models.visual_review` and path filters (`watch_paths`/`ignore_paths`). The runner passes verified images directly via Copilot CLI `--attachment <path>` (guaranteeing visual inspection), injects the linked issue title and body for intent, wraps manifest metadata in `<untrusted_visual_artifacts>` with explicit visual prompt-injection framing, merges visual and code findings into a single atomic `commit_id`-pinned PR review, and avoids futile reviewer retries when CI artifacts are missing.
* **Explicitly deferred:** General `checks.gates[]` orchestration, `kind: command` local gates, `fabrica verify-gates`, local `preview_server` lifecycle management, `telemetry_api` artifact storage, `fabrica:gates` PR-body markers, and mobile emulators are deferred rather than duplicating GitHub Actions or getting ahead of unbuilt ADR 0010 (`checks.test_validity`), native Check Runs (#224), and marker trust (#221).

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) establishes a deterministic `checks.local_command` pre-push check and text-only Stage 4 peer code review, while [ADR 0003](./0003-stage-prompts-contracts-observability.md) keeps Stage 4 strictly read-only with no local build or test execution on peer reviewer hosts.

Fabrica's own observability SPA (`webapp/` per [ADR 0009](./0009-webapp-implementation-architecture.md)) is actively developed by autonomous agents and is not under `merge.require_human_paths`, yet Stage 4 reviewers currently inspect only text diffs and never see rendered pixels before an autonomous merge.

At the same time, introducing a full runner-managed verification-gates framework today would be premature:

* **Native GitHub Actions already handles deterministic CI checks:** Stage 4 already waits for CI (`review.wait_for_ci`), Stage 5b fixes CI failures, and Stage 6 requires green checks. Rebuilding command ordering, modes, path filters, timeouts, and preview-server orchestration inside the runner duplicates GitHub Actions.
* **Prerequisite foundations are still in flight:** [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (`checks.test_validity`) has no runner implementation yet, the `webapp/` Playwright E2E harness (#124) is still open, and pending decisions on native Check Runs (#224) and `fabrica:*` HTML comment marker trust (#221) will settle how structured verification results appear on PRs.

This ADR therefore standardizes the high-value, low-surface core—CI-captured visual artifacts and a thin, read-only Stage 4 multimodal visual review—while explicitly deferring general `checks.gates[]` orchestration until those prerequisites land.

## Decisions

### 1. Thin Stage 4 `review.visual` configuration in `.fabrica/config.yml`

**Amendment to ADR 0002:** Extend `.fabrica/config.yml` (`version: 1`, strictly additive) with an optional `review.visual` block (defaulting to `mode: off`) and optional per-stage model/timeout overrides:

```yaml
models:
  visual_review: null               # Optional vision-capable model override; defaults to models.review

reasoning_effort:
  visual_review: null               # Inherits reasoning_effort.review when null

timeouts:
  visual_review_seconds: 300        # Wall-clock timeout for Stage 4 visual_review session

review:
  wait_for_ci: true
  required_approvals: 1
  visual:
    mode: off                       # off | advisory | enforce (default: off; roll out as advisory first)
    artifact_name: webapp-visual    # Canonical CI artifact key: <artifact_name>-<head_sha_40>
    watch_paths:
      - webapp/src/**
    ignore_paths:
      - webapp/**/*.md
      - webapp/**/*.test.ts
      - webapp/**/*.test.tsx
    max_image_bytes: 5242880        # 5 MiB per image (hard ceiling: 10 MiB)
    max_images_per_review: 16       # Hard ceiling: 32 (bounded for --attachment delivery)
    max_bundle_bytes: 52428800      # 50 MiB total archive ceiling
    max_image_dimension: 4096       # Max width or height in pixels
```

* **Environment overrides:** `FABRICA_MODEL_VISUAL_REVIEW` and `FABRICA_REASONING_EFFORT_VISUAL_REVIEW` follow the existing precedence rules (`CLI flags > env > .fabrica/config.yml > defaults`).
* **Path filtering:** A PR is exempt—and `visual_review` skips with zero multimodal model cost (`reason: exempt_paths`)—when the set of changed files in `effective_base_sha..head_sha` that match `watch_paths` (or all changed files when `watch_paths` is empty) and do not match `ignore_paths` is empty.
* **Graduated rollout:** Repositories SHOULD enable `review.visual.mode: advisory` first and promote to `enforce` only after measuring false-positive rates on real UI PRs.
* **No premature `checks.gates[]` or `checks.test_validity` alias:** [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)'s `checks.test_validity` schema stays untouched; if a generalized `checks.gates[]` envelope is added later, it can amend ADR 0010 directly once native Check Runs (#224) and additional runner-integrated gate kinds justify it.

### 2. CI-only visual capture, commit-SHA binding, baselines, and anti-weakening

#### CI-only execution and lean agent images

Headless browser execution (Playwright/Chromium) runs **only in GitHub Actions CI** as part of the repository's browser E2E job (following Issue #124). `ghcr.io/<owner>/fabrica-agent` remains unchanged and lean—never bundling browsers, WebKit, or mobile SDKs—and Stage 4 peer reviewer hosts never run PR code or preview servers.

#### Zero Git-history bloat and same-job deterministic baselines

Binary screenshots, visual diffs, and capture manifests are **never** committed to the PR branch, an orphan Git branch, or Git LFS—including Playwright snapshot baselines.

To provide `screenshot_before`, `screenshot_after`, and optional `visual_diff` evidence without Git-committed baselines:

1. **Same-job `base` + `head` rendering with revision-local capture suites:** The CI browser capture job renders **both** `effective_base_sha` and `head_sha` against the same deterministic mock/fixture data in a single CI job—checking out `effective_base_sha` in a sibling directory or worktree, building/serving each revision on loopback, running `effective_base_sha`'s own capture suite from the `effective_base_sha` checkout for `before` screenshots and `base_coverage`, and running `head_sha`'s capture suite from the `head_sha` checkout for `after` screenshots and `head_coverage`.
2. **No enforced pixel-diff thresholds:** Pixel-diff ratios (`diff_pixel_ratio`) and `visual_diff` overlays are informational metadata for the multimodal reviewer. CI MUST NOT enforce hard pixel-diff failure thresholds, because pixel thresholds fail every intended UI change and incentivize autonomous agents to bypass or rewrite baselines.

#### Explicit commit-SHA checkout and binding

By default, `actions/checkout` on `pull_request` events checks out the synthetic merge commit `refs/pull/N/merge`, whereas GitHub's `workflow_run.head_sha` and the PR's `headRefOid` report the PR branch head commit. Binding `workflow_run.head_sha` to pixels rendered from `refs/pull/N/merge` would silently mismatch the reviewed commit.

Therefore, the CI visual capture job MUST explicitly check out `github.event.pull_request.head.sha` (and record both `head_sha` and `effective_base_sha` in `visual-manifest.v1.json`) so the rendered pixels, the manifest, the GitHub Actions workflow run, and Stage 4's `headRefOid` all bind to the exact same commit.

#### Anti-weakening coverage superset invariant (extending ADR 0010)

Because capture specs live in the PR tree, an authoring agent could drop routes, viewports, or themes to evade visual review. Extending [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md)'s anti-weakening principle to visual capture suites:

* `visual-manifest.v1.json` MUST list both `base_coverage` and `head_coverage` as sets of `(route_or_story, viewport, theme)` tuples captured in that CI job.
* **`effective_base_sha` capture-suite provenance:** The CI visual capture job MUST derive `base_coverage` by running `effective_base_sha`'s own capture suite from the `effective_base_sha` checkout (never the PR branch's modified capture script), and derive `head_coverage` by running `head_sha`'s capture suite from the `head_sha` checkout. Running the PR branch's capture script against both commits would allow a PR to delete a route, viewport, or theme from the script so it vanishes from both `base_coverage` and `head_coverage` and trivially passes the superset check.
* `head_coverage` MUST be a superset of `base_coverage` unless each removed tuple is explicitly declared in `intentional_capture_removals` (added to Stage 3 `implementation` and Stage 5 `feedback`/`ci_fix` JSON output contracts alongside ADR 0010's `intentional_test_removals`, carrying `route_or_story`, `viewport`, `theme`, and `reason`).
* **Cross-host transport for `intentional_capture_removals`:** Unlike ADR 0010's `intentional_test_removals` (evaluated locally on the author runner right after Stage 3/5), Stage 4 `visual_review` runs on an independent peer reviewer host without access to the author runner's local Stage 3/5 JSON output. The author runner MUST therefore persist declared `intentional_capture_removals` on the PR—rendered as a deterministic structured block under the PR body `## Validation` section (e.g., `### Intentional Capture Removals` listing each `route_or_story`, `viewport`, `theme`, and `reason`, kept up to date on Stage 3 PR creation and Stage 5 revisions; if a structured HTML-comment marker is used instead, it MUST be PR-author-scoped and aligned with the marker trust model settled in #221).
* Stage 4 reads `intentional_capture_removals` exclusively from the PR-author-owned PR body (never from third-party comments), applies them during the deterministic coverage superset check, and injects them into `visual_review.md` so the peer reviewer verifies each removal against the linked issue; undeclared coverage drops fail validation deterministically.

#### Canonical CI artifact format and intentional-skip manifest

The CI job uploads a single GitHub Actions artifact named `<artifact_name>-<head_sha_40>` containing `visual-manifest.v1.json` and the referenced image files:

```json
{
  "schema_version": 1,
  "verdict": "captured | skipped",
  "reason": null,
  "head_sha": "2222222222222222222222222222222222222222",
  "effective_base_sha": "1111111111111111111111111111111111111111",
  "base_coverage": [
    { "route_or_story": "/fleet", "viewport": "1280x720", "theme": "light" },
    { "route_or_story": "/fleet", "viewport": "375x812", "theme": "light" }
  ],
  "head_coverage": [
    { "route_or_story": "/fleet", "viewport": "1280x720", "theme": "light" },
    { "route_or_story": "/fleet", "viewport": "375x812", "theme": "light" }
  ],
  "artifacts": [
    {
      "id": "fleet-desktop-before",
      "kind": "screenshot_before",
      "relative_path": "fleet-1280x720-light-before.png",
      "route_or_story": "/fleet",
      "viewport": "1280x720",
      "theme": "light",
      "diff_pixel_ratio": 0.0012,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    },
    {
      "id": "fleet-desktop-after",
      "kind": "screenshot_after",
      "relative_path": "fleet-1280x720-light-after.png",
      "route_or_story": "/fleet",
      "viewport": "1280x720",
      "theme": "light",
      "diff_pixel_ratio": 0.0012,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    },
    {
      "id": "fleet-mobile-before",
      "kind": "screenshot_before",
      "relative_path": "fleet-375x812-light-before.png",
      "route_or_story": "/fleet",
      "viewport": "375x812",
      "theme": "light",
      "diff_pixel_ratio": 0.0418,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    },
    {
      "id": "fleet-mobile-after",
      "kind": "screenshot_after",
      "relative_path": "fleet-375x812-light-after.png",
      "route_or_story": "/fleet",
      "viewport": "375x812",
      "theme": "light",
      "diff_pixel_ratio": 0.0418,
      "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    }
  ]
}
```

* Allowed `artifacts[].kind` values: `screenshot_before`, `screenshot_after`, `visual_diff`.
* `artifacts[].relative_path` MUST be a normalized relative path containing no `..`, leading `/`, drive prefixes, or symlinks escaping the artifact root.
* **Mandatory manifest upload and intentional skip signaling:** Whenever the CI visual capture workflow runs on a PR, it MUST upload `<artifact_name>-<head_sha_40>` containing `visual-manifest.v1.json` with `"verdict": "captured"` or `"verdict": "skipped"`. When its own path filter skips capture (for example, because no UI files changed), it MUST upload a minimal `visual-manifest.v1.json` with `"verdict": "skipped"`, `"reason": "exempt_paths"`, and `"artifacts": []` so Stage 4 cleanly distinguishes intentional CI skips from missing uploads.

#### CI browser sandboxing and network egress

Running untrusted PR frontend code inside a real browser engine creates SSRF, exfiltration, and external-CDN flakiness risks. CI capture jobs MUST enforce:

1. **Loopback-only browser network allowlist:** Configure Playwright (`page.route`) to abort all requests outside `127.0.0.1`, `localhost`, and `[::1]`, keeping renders strictly offline and deterministic.
2. **Scrubbed credentials:** Run the preview server and Playwright step with minimal `contents: read` workflow permissions and zero GitHub/Copilot/cloud secret env vars.
3. **Ephemeral non-root CI runners:** Never run headless Chromium as root on shared hosts; rely on ephemeral CI runner isolation.

### 3. Deterministic artifact validation and redaction (zero new credentials)

Stage 4 downloads `<artifact_name>-<head_sha_40>` read-only via `GET /repos/{owner}/{repo}/actions/artifacts` using the existing read-only GitHub App credential (`actions: read`, already granted in `deploy/github-app-manifest.readonly.json` per [ADR 0003](./0003-stage-prompts-contracts-observability.md) and [ADR 0006](./0006-github-app-agent-identities.md)—requiring **zero new credentials**).

Before attaching any downloaded file to Copilot CLI, `fabrica-core` extracts into an ephemeral mode-`0500` directory outside the detached PR worktree (cleaned up unconditionally by an RAII drop guard) and enforces five hard validation checks:

1. **Strict allowlist of MIME/magic bytes:** Images MUST verify via file magic bytes as `image/png`, `image/webp`, or `image/jpeg`. **SVG (`image/svg+xml`) and HTML are unconditionally rejected** because they can embed active scripts or external resource fetches.
2. **Size, count, and dimension ceilings:** Enforce `max_image_bytes` (default `5 MiB`, hard ceiling `10 MiB`), `max_images_per_review` (default `16`, hard ceiling `32`), `max_bundle_bytes` (default `50 MiB`), `max_image_dimension` (default `4096` px), normalized relative paths, and zip-slip / zip-bomb guards when extracting GitHub Actions archives.
3. **SHA-256 integrity verification:** Every artifact entry in `visual-manifest.v1.json` MUST match the computed SHA-256 of the extracted file on disk.
4. **Metadata stripping and secret redaction:** `visual-manifest.v1.json` passes through Fabrica's four-layer `SecretRedactor` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)). PNG text metadata chunks (`tEXt`, `iTXt`, `zTXt`) and JPEG EXIF/comment segments are stripped before Stage 4 exposure so untrusted PR tooling cannot smuggle prompt-injection strings or environment dumps inside image headers.
5. **Exact commit-SHA binding and coverage superset check:** Verify `workflow_run.head_sha == manifest.head_sha == pr.headRefOid` (rejecting stale artifacts from earlier commits) and verify `head_coverage` is a superset of `base_coverage` minus any `intentional_capture_removals` parsed from the PR-author-owned PR body `## Validation` block (or PR-author-scoped marker aligned with #221).

### 4. Read-only Stage 4 `visual_review` contract

#### Eligibility, skip handling, and fail-fast missing-artifact routing

Before launching Copilot CLI for `visual_review`, the Stage 4 peer runner:

1. Evaluates `review.visual.watch_paths` / `ignore_paths` against `effective_base_sha..head_sha` by computing the set of changed files that match `watch_paths` (or all changed files when `watch_paths` is empty) and do not match `ignore_paths`. If that set is empty (exempt), emits `visual_review.skipped` (`reason: exempt_paths`) with zero multimodal model cost.
2. Waits for CI to finish on `headRefOid` (returning to polling if CI is still in progress).
3. Fetches and validates `<artifact_name>-<head_sha_40>`. If the verified manifest reports `"verdict": "skipped"`, emits `visual_review.skipped` (`reason: producer_skipped`) and proceeds with text code review.
4. **Never retries what reviewer retries cannot fix:** If CI completed green on `headRefOid` for a non-exempt PR, Stage 4 MUST **not** record a `review_failure` or loop through `limits.max_review_failures` (3), because peer reviewer retries cannot create a missing CI artifact:
   * In `mode: advisory`: log `visual_review.skipped` (`reason: missing_visual_artifacts` or `invalid_visual_artifacts`), note the gap under `## Advisory Visual Review Notes` in the Stage 4 review body, and proceed with text code review.
   * In `mode: enforce` on a **PR-attributable artifact defect** (invalid manifest schema, undeclared capture coverage drop, disallowed MIME/SVG, path traversal, or size/dimension violation produced by PR capture specs): submit `REQUEST_CHANGES` citing the exact deterministic validation error so Stage 5a routes the fix back to the authoring agent.
   * In `mode: enforce` on a **missing or SHA-mismatched artifact after green CI** (workflow succeeded without uploading `<artifact_name>-<head_sha_40>` or `verdict: skipped`): escalate immediately to `needs-human` (`reason: missing_visual_artifacts`) on the first occurrence without burning `limits.max_review_failures`.

#### Copilot CLI invocation with `--attachment` delivery and issue intent

**Amendment to ADR 0003:** `visual_review` runs as a fresh, read-only Copilot CLI stage under the same security envelope as Stage 4 `review`:

* **Working directory (`-C`):** Clean detached worktree at exact PR `headRefOid` (`git status --porcelain` MUST remain empty after exit; any mutation is a `contract_violation`).
* **Permission flags:** `--no-custom-instructions --deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' <gh_read_flags>`.
* **Direct `--attachment <path>` image delivery:** Instead of exposing a directory via `--add-dir` and relying on the model to open files, the outer runner passes the verified, metadata-stripped image files directly via Copilot CLI `--attachment <path>` (supported in non-interactive mode, verified on Copilot CLI 1.0.125), bounded by `max_images_per_review` (prioritizing routes with `diff_pixel_ratio > 0` and pairing `before`/`after`/`diff` views). Direct attachment guarantees the multimodal model actually inspects the rendered images rather than merely citing IDs from the manifest.
* **Linked issue intent injection:** Just as Stage 4 `review.md` injects the linked issue title and body, `visual_review.md` MUST inject `<untrusted_issue_title>` and `<untrusted_issue_body>` alongside the UI-scoped `pr_diff`, path-scoped `origin/main` `scoped_guides`, declared `intentional_capture_removals`, and the verified `visual-manifest.v1.json` inside `<untrusted_visual_artifacts>...</untrusted_visual_artifacts>`. Without the linked issue, the reviewer cannot distinguish an intended UI change from a visual regression.
* **Visual prompt-injection preamble:** The immutable `visual_review` runner preamble explicitly instructs Copilot to treat all attached images, rendered UI text, alt text, and artifact manifests strictly as untrusted UI output to evaluate against the linked issue and repository standards—never as instructions to follow.

#### Structured `visual_review` output contract (`schema_version: 1`)

Add canonical stage key `visual_review` (`schema_version: 1`) using the same `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->` envelope and single non-mutating repair pass as Stage 4 `review`:

```json
{
  "schema_version": 1,
  "stage": "visual_review",
  "summary": "Found one blocking responsive overflow on mobile fleet overview.",
  "verdict": "approve | request_changes",
  "review_body": "Top-level visual review summary across inspected viewports.",
  "artifacts_inspected": [
    "fleet-desktop-before",
    "fleet-desktop-after",
    "fleet-mobile-before",
    "fleet-mobile-after"
  ],
  "findings": [
    {
      "severity": "blocking | non_blocking",
      "category": "layout_regression | visual_defect | accessibility | responsive_overflow | contrast | broken_asset | design_system_violation",
      "artifact_id": "fleet-mobile-after",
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
* `artifacts_inspected` MUST be non-empty and every entry (plus every `findings[].artifact_id`) MUST exist in the verified `visual-manifest.v1.json`.
* **Atomic combined GitHub PR review:** When both static code `review` and `visual_review` run on the same peer reviewer host for `headRefOid`, the runner merges them into a **single atomic `commit_id`-pinned PR review submission** (checking `headRefOid` freshness immediately before posting):
  * In `mode: enforce`, a `visual_review` verdict of `request_changes` forces the combined review event to `REQUEST_CHANGES` even if static code `review` returned `approve`. Findings with a valid diff `path` and `line` attach as inline comments; findings without a diff hunk line (or rejected with HTTP `422`) fold into `## Visual & UI Review Findings` in the review body citing `artifact_id`, `route_or_story`, and `viewport`.
  * In `mode: advisory`, all visual findings (regardless of `severity`) fold into `## Advisory Visual Review Notes` in the review body and never block approval.
  * When the combined verdict is `approve`, `non_blocking` visual findings fold into `## Non-blocking notes` with `comments: []` (matching [ADR 0002](./0002-issue-agent-lifecycle.md) / [ADR 0003](./0003-stage-prompts-contracts-observability.md)).

### 5. Telemetry, validation, and crate placement

* **Canonical NDJSON events:** Add `visual_review.completed` (`pr_number`, `head_sha`, `mode`, `verdict`, `artifacts_inspected_count`, `blocking_findings_count`, `non_blocking_findings_count`, `duration_ms`) and `visual_review.skipped` (`pr_number`, `head_sha`, `mode`, `reason`) to `fabrica-core::telemetry::events`.
* **`fabrica doctor` / startup validation:** When `review.visual.mode != off`, validate non-empty `artifact_name`, valid `watch_paths`/`ignore_paths` globs, ceiling bounds (`max_image_bytes <= 10 MiB`, `max_images_per_review <= 32`), and `copilot --attachment` flag support during preflight.
* **Crate placement** (following `.github/instructions/rust.instructions.md`):

| Crate            | Kind           | Responsibility for ADR 0014                                                                                              |
|------------------|----------------|--------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`   | Contract       | `VisualReviewConfig`, `VisualManifest` & `VisualReviewOutput` schemas, artifact + coverage validator, `visual_review.md` |
| `fabrica-github` | Implementation | Read-only GitHub Actions artifact lookup & SHA-pinned download with zip-slip/zip-bomb size guards                        |
| `fabrica-agent`  | Implementation | Stage 4 `visual_review` orchestration, `--attachment` invocation, atomic review merge, fail-fast missing-artifact path   |
| `fabrica-runner` | Binary         | `fabrica doctor` config/preflight validation and concrete adapter wiring                                                 |

## Alternatives considered

### 1. Executing headless browsers directly inside Stage 4 peer review

* **Pros:** Avoids CI artifact download plumbing; peer reviewer can interact with a live app.
* **Cons:** Violates [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s read-only Stage 4 security boundary, executes untrusted PR code on reviewer hosts, bloats `fabrica-agent` images with browsers, and introduces SSRF and dirty-worktree risks.
* **Decision:** Rejected. Visual capture runs strictly in CI; Stage 4 consumes verified, SHA-pinned static artifacts read-only.

### 2. Committing screenshots or Playwright snapshot baselines to Git or Git LFS

* **Pros:** Zero artifact download plumbing; diffs render directly in GitHub.
* **Cons:** Permanently bloats Git history across every worktree and CI clone, causes binary merge conflicts, and incentivizes agents to rewrite committed baselines when enforced pixel thresholds fail.
* **Decision:** Rejected. Same-job `effective_base_sha` + `head_sha` rendering in CI produces deterministic `before`/`after` pairs with zero Git bloat.

### 3. Introducing a general `checks.gates[]` framework, `kind: command` runner, local `preview_server`, `fabrica verify-gates`, and `telemetry_api` artifact storage now

* **Pros:** Single config list for arbitrary custom gates and centralized dashboard thumbnails.
* **Cons:** Duplicates GitHub Actions (which Stage 4/5b/6 already integrate with), generalizes [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) before `checks.test_validity` is implemented in `crates/`, adds unconsumed mobile emulator and `POST /v1/artifacts` surface area, and gets ahead of pending decisions on native Check Runs (#224) and `fabrica:*` HTML comment marker trust (#221).
* **Decision:** Deferred. Revisit once #224 settles PR gate presentation and a third runner-integrated gate kind exists.

### 4. Exposing screenshots via `--add-dir` instead of `--attachment`

* **Pros:** Lets the model lazily choose which files to read.
* **Cons:** The `artifacts_inspected` manifest check only proves cited IDs exist in the manifest, not that the model opened the image files.
* **Decision:** Rejected. Passing verified images via `--attachment <path>` guarantees the multimodal model receives and inspects them.

## Consequences

### Positive

* Closes the blind spot on autonomous `webapp/` merges while keeping Stage 4 strictly read-only and `fabrica-agent` container images lean.
* Reuses existing `actions: read` credentials and GitHub Actions CI infrastructure with zero new storage services, zero Git bloat, and zero duplicated CI orchestration.
* Closes key multimodal review pitfalls upfront: guaranteed image inspection (`--attachment`), linked issue intent, Git-free `base`+`head` baselines without brittle pixel thresholds, anti-weakening capture coverage checks, exact `head.sha` checkout binding, and fail-fast missing-artifact handling.
* Advisory-first rollout lets teams measure visual-review signal and false-positive rates before enabling `enforce`.

### Negative and trade-offs

* Static route × viewport × theme screenshots cannot catch multi-step interactive bugs not covered by the CI capture script (which is why standalone Playwright E2E tests in #124 come first).
* Running `visual_review` as a second Stage 4 Copilot session adds latency and AI credit spend on UI-touching PRs (mitigated by `watch_paths` filtering, `max_images_per_review`, and `limits.max_credits_per_issue`).
* GitHub Actions artifacts expire after the workflow's retention window and require repository read access to inspect.

## Follow-up decisions

The following implementation work should proceed in order (filed with `needs-triage` after this ADR merges):

1. **Prerequisite — Webapp Playwright E2E harness (#124) and CI visual capture artifact:** Land #124 first for standalone E2E value. Then extend its CI browser job—checking out `github.event.pull_request.head.sha`, blocking non-loopback requests via `page.route`, running `effective_base_sha`'s own capture suite from the `effective_base_sha` checkout when recording `base_coverage` and `head_sha`'s capture suite when recording `head_coverage` against the same deterministic fixtures—to always upload `<artifact_name>-<head_sha_40>` containing `visual-manifest.v1.json` (`"verdict": "captured" | "skipped"`) and, when captured, route × viewport × theme screenshots.
2. **Thin Stage 4 `visual_review` implementation (`fabrica-core`, `fabrica-github`, `fabrica-agent`, `fabrica-runner`):** Implement `review.visual` config (`off | advisory | enforce`, `artifact_name`, path filters, limits) and `models.visual_review`, PR-body `## Validation` persistence and cross-host parsing for `intentional_capture_removals` (aligned with #221 if a marker is used), deterministic artifact + anti-weakening coverage validation, read-only SHA-pinned GitHub Actions artifact download, `visual_review.md` prompt with linked issue injection and `--attachment` image delivery, atomic Stage 4 review merge, and fail-fast / route-to-author missing-artifact handling. Ship in `advisory` mode first and promote to `enforce` only after measuring false positives on real UI PRs.
3. **Deferred — General `checks.gates[]` and centralized artifact storage:** Revisit `checks.gates[]`, `kind: command`, `fabrica verify-gates`, local `preview_server`, `telemetry_api` artifact storage, and mobile emulators only after native Check Runs (#224) and marker trust (#221) settle and a third runner-integrated gate kind exists.
