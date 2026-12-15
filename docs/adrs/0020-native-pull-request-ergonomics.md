---
title: "ADR 0020: Native Pull Request Ergonomics (Draft PR Lifecycle, Human Review Requests, and Suggestion Blocks)"
description: Defines adoption of native GitHub Draft Pull Request lifecycle transitions, best-effort human requested_reviewers on Stage 6 handoffs and PR escalations, and Stage 4/5a GitHub suggestion code blocks while keeping needs-review authoritative for peer discovery
author: Tim Park
ms.date: 2026-12-15
ms.topic: concept
subsystems:
  - agent
  - config
keywords:
  - adr
  - pull request
  - draft pr
  - requested_reviewers
  - suggestion blocks
  - code review
  - ergonomics
estimated_reading_time: 13
---

## Decision summary

* Status: Accepted (2026-12-15); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds native Draft PR lifecycle transitions across Stages 1, 3, 5, and 6, best-effort human `requested_reviewers` on Stage 6a handoffs and Stage 4/5 PR escalations, and additive `review` configuration in `.fabrica/config.yml` while retaining `needs-review` as the authoritative Stage 1 Tier 2 discovery filter) and [ADR 0003](./0003-stage-prompts-contracts-observability.md) (extends Stage 4 `ReviewFinding` with optional `suggested_code` alongside backward-compatible prose `suggestion`, defines single-hunk validation and fence-safe GitHub ```` ```suggestion ```` rendering, specifies Stage 5a's guarded deterministic peer-suggestion fast-path with automatic fallback to high-precision Copilot hints, and adds additive PR-ergonomics NDJSON telemetry events).
* Subsystems: `agent`, `config`
* **Draft PR lifecycle (`review.draft_pr_lifecycle: true` default):**
  * When `review.draft_pr_lifecycle: true` and `review.wait_for_ci: true`, Stage 3 opens PRs with `"draft": true` (keeping `needs-review` applied so the author returns to Stage 1 without blocking on CI). Once CI passes on `headRefOid`, the authoring runner promotes the PR in Stage 1 Tier 1c via a lightweight, zero-worktree GraphQL `markPullRequestReadyForReview` mutation—suppressing premature `CODEOWNERS` notifications and blocking accidental merges while avoiding duplicate CI runs on standard `on: pull_request` workflows (whose default activity types `opened`, `synchronize`, `reopened` exclude `ready_for_review`).
  * During active Stage 5 rework (5a on `REQUEST_CHANGES` or before pushing commits, 5b on `pr_regression` fixes, and 5c before pushing default-branch syncs), the authoring runner converts Ready PRs to Draft via GraphQL `convertPullRequestToDraft`, keeping the PR in Draft while rework CI runs (or promoting immediately after push when `review.wait_for_ci: false`). Stage 6a always ensures `!is_draft` before human merge handoff or automated merge.
  * GitHub Free private repositories that reject Draft PRs (`HTTP 422` / GraphQL plan error) degrade gracefully to Ready PRs with a one-time `pr.draft_unsupported` warning—zero failures and zero new GitHub App scopes beyond [ADR 0006](./0006-github-app-agent-identities.md)'s baseline `pull_requests: write`.
* **Backward compatibility with `needs-review`:** `needs-review` remains the authoritative Stage 1 Tier 2 review-queue label alongside `!pr.is_draft` (which prevents peers from ever claiming human-drafted or actively reworked PRs), preserving multi-approval quorum tracking (`review.required_approvals > 1`), dashboards, and filters.
* **Human `requested_reviewers` (`review.request_human_reviewers: all | handoff_only | off`, default `all`):** On Stage 6a human merge handoff (`handoff_for_human_merge`) and, under `all`, Stage 5 (`escalate_pr_to_human`) and Stage 4 (`max_review_failures_exceeded`) PR escalations, the runner issues a best-effort `POST /repos/{owner}/{repo}/pulls/{pr}/requested_reviewers` for the resolved human owner so PRs needing human attention appear in GitHub's native **Review requests** inbox. Self-review (`human == pr_author`), bot actors, and already-approved `.github/workflows/**` manual-merge handoffs are skipped deterministically, and HTTP `403`/`404`/`422` rejections (such as non-collaborator issue creators on public repositories) log a warning without aborting handoff or escalation.
* **Stage 4/5a native ```` ```suggestion ```` blocks (`review.auto_apply_peer_suggestions: true` default):**
  * Extends `ReviewFinding` (`schema_version: 1`) with optional `suggested_code: Option<String>` while preserving existing prose `suggestion: Option<String>` untouched for backward compatibility.
  * Stage 4 validates `suggested_code` deterministically against a strengthened single-hunk `DiffLineMap` (`side == RIGHT`, contiguous hunk) and the local detached review worktree file slice (non-empty diff, bounded span/size, no NUL/control characters), wraps it with a CommonMark §4.5 dynamic backtick fence (`max(3, max_consecutive_backticks + 1)`) to eliminate code-fence breakout/marker injection, and degrades invalid suggestions per-finding without failing the review. Folded `APPROVE` notes and HTTP `422` fallbacks render plain code blocks rather than broken top-level ```` ```suggestion ```` fences.
  * Stage 5a hydrates `startLine`, `diffSide`, `startDiffSide`, and comment `commit.oid` in the existing `get_pr_review_threads` GraphQL query. When `review.auto_apply_peer_suggestions: true` and `checks.local_command` is configured, Stage 5a attempts a tightly gated deterministic fast-path exclusively for trusted peer-agent ([ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)) single-suggestion `REQUEST_CHANGES` reviews outside `merge.require_human_paths`, committing only if `checks.local_command` passes and otherwise resetting the worktree cleanly and falling back to a normal Stage 5a Copilot session with all parsed suggestions (peer and human) injected as high-precision hints.

## Context

Fabrica's current pull request lifecycle across Stages 3–6 ([ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0003](./0003-stage-prompts-contracts-observability.md)) relies on labels, issue assignees, and prose comments while bypassing three native GitHub Pull Request features that directly improve human-agent collaboration:

1. **No Draft Pull Request lifecycle:** `GhClient::create_pull_request` (`crates/fabrica-github/src/gh.rs`) opens every Stage 3 PR immediately as Ready for review (`draft` omitted) and relies solely on `needs-review` and `review.wait_for_ci`. Neither `GhPullRequest` nor `AgentPullRequest` tracks `draft` or `node_id`. As a result, `CODEOWNERS` notifications fire before initial remote CI passes, humans browsing open PRs cannot distinguish active Stage 5 CI-fixing/rework PRs from merge-ready PRs, and accidental early merges are not natively blocked by GitHub's Draft lock.
2. **Missing human `requested_reviewers` on Stage 6 handoffs and PR escalations:** `handoff_for_human_merge` (`crates/fabrica-agent/src/stage6_7.rs`) and `escalate_pr_to_human` (`crates/fabrica-agent/src/stage5.rs`) assign the resolved human owner on the linked *issue* and post comments, but never call `POST /repos/{owner}/{repo}/pulls/{pr}/requested_reviewers`. Reserved-path PRs awaiting human sign-off—and escalated PRs requiring human intervention—never surface in the human's native GitHub **Review requests** inbox (`is:open is:pr review-requested:@me`).
3. **Prose-only Stage 4 suggestions:** `ReviewFinding` (`crates/fabrica-core/src/output.rs`) already defines `end_line: Option<u32>`, `side: DiffSide`, and `suggestion: Option<String>`, but `build_review_submission` (`crates/fabrica-core/src/convergence.rs`) renders `suggestion` exclusively as free-form Markdown prose (`**Suggestion:** ...`). Even for unambiguous single-hunk mechanical fixes (typos, clippy lints, missing imports, one-line guards), peer reviewers cannot emit GitHub's native ```` ```suggestion ```` blocks, denying humans one-click "Commit suggestion" ergonomics and forcing Stage 5a to spawn a full Copilot CLI session just to re-read context and apply an exact one-line edit.

At the same time, adopting these native features requires careful handling of real GitHub platform constraints and Fabrica safety invariants:

* **GitHub plan asymmetry:** Private repositories on GitHub Free personal accounts do not support Draft Pull Requests (`draft: true` / `convertPullRequestToDraft`).
* **GitHub Actions trigger semantics:** Careless Draft -> Ready transitions can trigger duplicate CI runs on workflows subscribing to `pull_request` `ready_for_review`, or deadlock workflows that skip jobs on Draft PRs (`if: !github.event.pull_request.draft`).
* **Reviewer eligibility rules:** `POST /pulls/{pr}/requested_reviewers` fails with HTTP `422` when the resolved human is the PR author, a `[bot]` account, or a non-collaborator on a public repository.
* **Trust-boundary and Markdown injection safety ([ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)):** Unescaped backticks inside a ```` ```suggestion ```` block can break out of the code fence into raw comment Markdown, and untrusted external commenters on public repositories must never be able to trigger unreviewed automated commits in Stage 5a.
* **Backward compatibility with existing schemas:** Repurposing the existing prose `ReviewFinding.suggestion` field into raw replacement code would silently corrupt existing prose remediations into broken GitHub suggestion diffs.

This ADR specifies the exact state transitions, API contracts, validation and trust rules, configuration schema, and telemetry for all three native PR ergonomics features.

## Decisions

### 1. Native Draft Pull Request lifecycle (`review.draft_pr_lifecycle`)

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md):** Add `review.draft_pr_lifecycle: bool` (default `true`) to `.fabrica/config.yml`, extend `AgentPullRequest` and `CreatedPullRequest` with `node_id: Option<String>` and `is_draft: bool`, and manage Draft/Ready state across Stages 1, 3, 5, and 6 exclusively from the authoring agent.

#### Author-owned state transition table

The authoring agent exclusively owns Draft/Ready transitions on its PRs, preserving [ADR 0002](./0002-issue-agent-lifecycle.md)'s single-writer ownership boundary. Peer agents never mutate an authored PR's Draft state.

| Lifecycle point                       | Precondition (`draft_pr_lifecycle: true`)                                                                                                 | Mutation                                                                                         | Label & return behavior                                                                                                                                                                                                                                                                                                                              |
|---------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **Stage 3 PR creation**               | `review.wait_for_ci: true`                                                                                                                | `POST /repos/{owner}/{repo}/pulls` with `"draft": true`                                          | Apply `needs-review`, update Backlog `Outcome`, return to Stage 1 (author stays non-blocking while CI runs)                                                                                                                                                                                                                                          |
| **Stage 3 PR creation**               | `review.wait_for_ci: false`                                                                                                               | `POST /repos/{owner}/{repo}/pulls` with `"draft": false`                                         | Apply `needs-review`, update Backlog `Outcome`, return to Stage 1                                                                                                                                                                                                                                                                                    |
| **Stage 1 Tier 1c promotion**         | Authored open PR with `is_draft == true`, `needs-review` present, `needs-human` absent, and `ci_summary.status == Passed` on `headRefOid` | GraphQL `markPullRequestReadyForReview(pullRequestId: node_id)` (zero worktree, single mutation) | Keep `needs-review` intact; emit `pr.draft_state_changed` (`reason: "ci_passed"`); continue Stage 1 so Tier 2 peers claim immediately                                                                                                                                                                                                                |
| **Stage 5a feedback rework**          | `!is_draft` and (`changes_requested` on entry OR right before pushing new commits when `!changes_requested`)                              | GraphQL `convertPullRequestToDraft(pullRequestId: node_id)`                                      | Zero-commit runs on already-approved PRs (`!changes_requested`) never flap Draft state. After push + `needs-review`: stay Draft when `wait_for_ci: true`; promote immediately via `markPullRequestReadyForReview` when `wait_for_ci: false`                                                                                                          |
| **Stage 5b CI fix (`pr_regression`)** | `!is_draft` before invoking `ci_fix` / pushing a `pr_regression` fix                                                                      | GraphQL `convertPullRequestToDraft(pullRequestId: node_id)`                                      | `inherited_from_main`, `infra_flake`, and `transient_flake` zero-commit paths never flap Draft state. After push: stay Draft when `wait_for_ci: true` (Tier 1c promotes once CI passes, or Stage 5b promotes after `watch_pr_ci_until_terminal` succeeds if returning straight to Stage 6); promote immediately after push when `wait_for_ci: false` |
| **Stage 5c default-branch sync**      | `!is_draft` before pushing a Stage 5c merge/conflict-resolution commit                                                                    | GraphQL `convertPullRequestToDraft(pullRequestId: node_id)`                                      | Already-up-to-date checks never flap Draft state. After push: stay Draft while CI runs on the synced head SHA (promoted by Tier 1c if re-approval is needed, or right before Stage 6 once CI passes)                                                                                                                                                 |
| **Stage 6a entry (handoff or merge)** | `is_draft == true` immediately before `handoff_for_human_merge` or `merge_pull_request`                                                   | GraphQL `markPullRequestReadyForReview(pullRequestId: node_id)`                                  | Guarantees Stage 6 never attempts to merge a Draft PR or hand off a Draft PR to a human reviewer                                                                                                                                                                                                                                                     |
| **Stage 5 human escalation**          | `escalate_pr_to_human`                                                                                                                    | Preserve current Draft state (no transition)                                                     | If already Draft due to failing CI or active rework, staying Draft prevents accidental merge while the human investigates; if already Ready, leave Ready                                                                                                                                                                                             |

When `review.draft_pr_lifecycle: false`, Stage 3 always opens Ready (`"draft": false`) and the runner never invokes `convertPullRequestToDraft` or auto-promotes Draft PRs in Tier 1c.

#### GitHub API surface and permissions

* **REST PR creation & hydration:** `GhPullRequest` and `GhCreatedPullRequest` (`crates/fabrica-github/src/gh.rs`) deserialize `"node_id"` (`Option<String>`) and `"draft"` (`#[serde(default)] pub draft: bool`) from the existing `/repos/{owner}/{repo}/pulls` and `/repos/{owner}/{repo}/pulls/{pr}` responses at **zero extra API cost**.
* **GraphQL Draft transitions:** GitHub REST `PATCH /pulls/{pr}` does not support toggling `draft`. `GhClient` adds two GraphQL mutations using the PR's `node_id`:
  * `markPullRequestReadyForReview(input: { pullRequestId: $id }) { pullRequest { isDraft } }`
  * `convertPullRequestToDraft(input: { pullRequestId: $id }) { pullRequest { isDraft } }`
  * Both require only `pull_requests: write`, which is **already present** in [ADR 0006](./0006-github-app-agent-identities.md)'s baseline agent GitHub App manifest. No new App scopes or token permissions are required.
* **Idempotency:** If a concurrent transition already placed the PR in the target state, both mutations succeed cleanly (or treat "already draft" / "not a draft" GraphQL responses as `DraftTransitionOutcome::NoOp`).

#### GitHub Free private-repository plan fallback

Private repositories on GitHub Free personal accounts do not support Draft Pull Requests. The runner degrades gracefully rather than escalating or blocking work:

1. **On `POST /repos/{owner}/{repo}/pulls` with `"draft": true`:** If GitHub returns HTTP `422` whose response message indicates Draft PRs are not supported for the repository/plan (e.g., `"Draft pull requests are not supported"`), `GhClient::create_pull_request` retries once with `"draft": false`, returns `CreatedPullRequest { is_draft: false, .. }`, and the runner emits a once-per-process `warn` event `pr.draft_unsupported` (`operation: "create_draft"`).
2. **On `convertPullRequestToDraft` / `markPullRequestReadyForReview`:** If GraphQL returns a `FORBIDDEN` or `UNPROCESSABLE` plan-restriction error (or if `node_id` is unavailable), `AgentGitHubPort` returns `DraftTransitionOutcome::UnsupportedPlan { details }`; the runner emits a once-per-process `warn` event `pr.draft_unsupported` and continues Stage 5 normally without failing or escalating.
3. **No silent infinite retries:** Once a runner process observes `UnsupportedPlan` for a repository, it caches that process-local flag for the remainder of the run so subsequent Stage 3/5 transitions skip unsupported Draft mutations cleanly without repeated `422`/`FORBIDDEN` noise.

#### GitHub Actions CI trigger interaction and duplicate-run prevention

GitHub Actions evaluates `on: pull_request` differently depending on workflow configuration:

| Repository workflow pattern                                                               | Behavior with `draft_pr_lifecycle: true`                                                                                                                                                                                                                                             | Duplicate CI risk / guidance                                                                                                                |
|-------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------|
| **Standard default `on: pull_request:`** (e.g., Fabrica's own `.github/workflows/ci.yml`) | Default activity types are `opened`, `synchronize`, and `reopened` (**excluding** `ready_for_review`). CI runs once on `opened` (Draft) and once per `synchronize` push; `markPullRequestReadyForReview` triggers **zero** extra CI runs and existing green check runs remain valid. | **Zero duplicate CI runs.** Recommended configuration.                                                                                      |
| **Explicit `types: [..., ready_for_review]` without draft skipping**                      | `opened` runs CI on Draft, then `markPullRequestReadyForReview` triggers a **second** CI run on the identical `headRefOid`.                                                                                                                                                          | **Duplicate CI run.** Repositories should remove `ready_for_review` from `on.pull_request.types` or set `review.draft_pr_lifecycle: false`. |
| **Jobs skipped on drafts (`if: !github.event.pull_request.draft`)**                       | Jobs on a Draft PR conclude `"skipped"` (or do not run), which can bypass real CI if `ready_for_review` is absent or race Tier 2 if `ready_for_review` starts CI after promotion.                                                                                                    | **Incompatible with Draft-until-CI-green.** Repositories using draft-skipping job guards MUST set `review.draft_pr_lifecycle: false`.       |

To prevent silent misconfiguration in adopting repositories:

* `fabrica doctor` adds a best-effort static advisory check: when `review.draft_pr_lifecycle: true` and any workflow file under `.github/workflows/*.yml` or `.github/workflows/*.yaml` references `ready_for_review` or `pull_request.draft`, `fabrica doctor` prints a non-fatal warning explaining the trade-off and recommending either standard `on: pull_request` triggers or `review.draft_pr_lifecycle: false`.
* **Human pause semantics:** When `review.draft_pr_lifecycle: true`, applying the `needs-human` label remains the authoritative way for a human to pause an agent-owned PR (blocking Tier 1c promotion, Stage 5, and Tier 2).

#### Backward compatibility with `needs-review` (Stage 1 Tier 1a and Tier 2)

`needs-review` **remains the authoritative Stage 1 Tier 2 review-queue label**, paired with `!pr.is_draft`:

* `is_peer_pr_candidate_for_tier2` (`crates/fabrica-core/src/convergence.rs`) requires `pr.state == "open"`, `!pr.is_draft`, `author != @me`, `needs-review` present, and `needs-human` absent.
* `is_interrupted_peer_review` (Stage 1 Tier 1a) also requires `!pr.is_draft`; if a claimed PR was converted to Draft (for example, by a human or concurrent author rework), the peer releases its stale review claim cleanly without submitting a review.
* Keeping `needs-review` authoritative guarantees:
  1. Unrelated human-authored Ready PRs in the repository are never claimed by the agent pool.
  2. Multi-approval quorum (`review.required_approvals > 1`) continues tracking remaining peer slots via `needs-review` on a Ready PR until quorum is met.
  3. Ready PRs awaiting Stage 6 merge, Stage 6a human sign-off, or Stage 5a rework on Free private repos (where Draft conversion is unavailable) are never re-claimed by Tier 2.
  4. Existing observability queries, saved GitHub filters, and dashboards filtering on `label:needs-review` continue working unchanged.

### 2. Human `requested_reviewers` on Stage 6 handoffs and PR escalations

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md):** Add `review.request_human_reviewers: all | handoff_only | off` (default `all`) to `.fabrica/config.yml` and issue best-effort `POST /repos/{owner}/{repo}/pulls/{pr}/requested_reviewers` calls alongside existing issue assignment and comments.

#### Trigger points

| Trigger point                                                                                                                                                                  | Active when `request_human_reviewers` is | Target human                                               |
|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------------------------------------|------------------------------------------------------------|
| **Stage 6a human merge gate handoff** (`handoff_for_human_merge` in `crates/fabrica-agent/src/stage6_7.rs`)                                                                    | `all`, `handoff_only`                    | `human.assignee` from `resolve_human_owner`                |
| **Stage 5 PR escalation** (`escalate_pr_to_human` in `crates/fabrica-agent/src/stage5.rs`)                                                                                     | `all`                                    | `human.assignee` from `resolve_human_owner`                |
| **Stage 4 PR escalation** (`handle_stage4_terminal_failure` in `crates/fabrica-agent/src/stage4.rs` when `max_review_failures` is reached and `linked_issue_number` is `Some`) | `all`                                    | Best-effort `resolve_human_owner` on `linked_issue_number` |

Issue-only escalations with no open PR (Stage 2 readiness bounces, Stage 3 pre-PR failures) are unaffected and continue using native issue assignment.

#### Pre-checks and fail-open error handling

Before calling `POST /repos/{owner}/{repo}/pulls/{pr}/requested_reviewers` with `{"reviewers": [login]}`, the runner enforces four deterministic guards:

1. **No human resolved (`human.assignee.is_none()`):** Skip and emit `pr.review_request_skipped` (`reason: "no_human_resolved"`).
2. **Self-review guard (`login.eq_ignore_ascii_case(pr_author)`):** Skip without calling GitHub (GitHub always rejects requesting review from the PR author with HTTP `422`) and emit `pr.review_request_skipped` (`reason: "pr_author"`).
3. **Bot actor guard (`is_bot_login(login)`):** Skip without calling GitHub (GitHub rejects `[bot]` App logins in `requested_reviewers` with HTTP `422`) and emit `pr.review_request_skipped` (`reason: "bot_actor"`).
4. **Already-approved manual-merge fallback (Stage 6a):** When `handoff_for_human_merge` is entered with `manual_merge_only_reason.is_some()` (for example, `.github/workflows/**` changes lacking `workflows: write`) AND `login` already holds an active `APPROVED` review pinned to `head_sha`, skip requesting a redundant re-review and emit `pr.review_request_skipped` (`reason: "already_approved_head"`).

API execution is **strictly best-effort and never aborts handoff or escalation**:

* `GhClient::request_pr_reviewers` calls `POST /repos/{owner}/{repo}/pulls/{pr}/requested_reviewers` via `api_request_allowing_statuses(..., &[403, 404, 422])` (requiring only the existing baseline `pull_requests: write` permission).
* HTTP `200`/`201` returns `ReviewRequestOutcome::Requested` (GitHub treats already-requested reviewers idempotently) and emits `pr.review_requested`.
* HTTP `422` (for example, an external issue creator on a public repository who lacks collaborator status), HTTP `403` (org review-request policy), HTTP `404` (deleted/renamed account), or any transport error returns `ReviewRequestOutcome::Rejected` / logs `pr.review_request_failed` (`warn`) and **never** prevents posting the handoff/escalation comment, applying `needs-human`, assigning the linked issue, or updating the Backlog.

### 3. Stage 4 ```` ```suggestion ```` blocks and Stage 5a consumption

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Extend the Stage 4 `review` output contract with an optional `suggested_code` field for single-hunk mechanical replacements, enforce deterministic single-hunk + worktree + CommonMark fence validation before submission, and adopt a guarded deterministic Stage 5a fast-path with automatic fallback to high-precision Copilot hints.

#### Stage 4 `ReviewFinding` JSON contract extension (`schema_version: 1`)

`ReviewFinding` in `crates/fabrica-core/src/output.rs` already carries `suggestion: Option<String>` used as optional free-form prose remediation (`**Suggestion:** ...`). To stay 100% backward compatible within `schema_version: 1`, `suggestion` keeps its existing prose semantics and `ReviewFinding` adds an optional `suggested_code` field (`#[serde(default)]`):

```json
{
  "severity": "blocking",
  "path": "crates/fabrica-core/src/config.rs",
  "line": 84,
  "end_line": 86,
  "side": "RIGHT",
  "comment": "Trim whitespace before parsing the mode enum so trailing spaces do not fail config load.",
  "suggestion": null,
  "suggested_code": "    match s.trim().to_ascii_lowercase().as_str() {\n        \"all\" => Ok(Self::All),\n        \"handoff_only\" => Ok(Self::HandoffOnly),"
}
```

* `suggested_code` is strictly **optional** (`null` / omitted for design, architectural, multi-file, or non-mechanical findings).
* When provided, `suggested_code` MUST contain the **exact drop-in replacement lines** for `line..=end_line` (or single line `line` when `end_line` is `null`) on `side: "RIGHT"`, preserving indentation, with **no** surrounding Markdown code fences and **no** unified diff `+`/`-` prefixes.
* Built-in `crates/fabrica-core/prompts/review.md` instructs Stage 4 to populate `suggested_code` only for small, unambiguous, self-contained single-hunk mechanical fixes (typos, lints, missing imports, simple one-hunk guards).

#### Deterministic validation and fence-injection safety rules

To ensure a bad `suggested_code` never discards a valid blocking review finding or wastes a Copilot repair pass, `validate_review` (`crates/fabrica-core/src/output.rs`) keeps `suggested_code` structurally permissive (rejecting only embedded NUL bytes `\0`), while Stage 4 runs a deterministic per-finding validator before `review_wt.cleanup()` and inside `build_review_submission` (`crates/fabrica-core/src/convergence.rs`). Every rule below MUST hold for a finding's `suggested_code` to render as a native GitHub ```` ```suggestion ```` block:

1. **Verdict & inline eligibility:** `verdict == ReviewVerdict::RequestChanges`, `!fold_all`, and the finding is posted as an inline comment in `comments[]`. (On `verdict == ReviewVerdict::Approve`, out-of-diff findings, or HTTP `422` folded retries, GitHub does not render ```` ```suggestion ```` in top-level review bodies; `build_review_submission` renders `suggested_code` as a plain fenced code block under an indented `- **Suggested code:**` sub-bullet instead.)
2. **`RIGHT` side only:** `finding.side == DiffSide::Right` (GitHub does not support actionable suggestions on `LEFT` deleted-line comments).
3. **Single contiguous diff hunk:** Strengthen `DiffLineMap` (`crates/fabrica-core/src/convergence.rs`) to record per-hunk `RIGHT` line intervals `(hunk_start..=hunk_end)` alongside existing line sets, and require `line..=effective_end_line` to lie completely within **one single diff hunk** of `finding.path`. (Checking endpoints alone is insufficient because spanning a hunk gap triggers GitHub HTTP `422` or would delete untouched lines between hunks.)
4. **Worktree file-slice verification & non-empty diff:** Before cleaning up the detached Stage 4 review worktree (`review_wt` at `reviewed_head_sha`), read `finding.path` in `review_wt.path()` (rejecting path traversal or symlinks escaping the worktree):
   * Verify `1 <= line <= effective_end_line <= total_file_lines`.
   * Normalize `\r\n` to `\n` and strip a single optional trailing `\n` from `suggested_code`.
   * Require **non-empty replacement** (`!normalized.is_empty()` — preventing accidental line deletion from hallucinated empty strings; pure deletions should use prose or include an adjacent surviving context line in `line..=end_line`).
   * Require a **non-empty diff** (`normalized != original_slice_joined_with_lf`) so no-op identical suggestions are rejected.
5. **Size and span bounds:**
   * Target line span `effective_end_line - line + 1 <= 25` lines.
   * Replacement length `<= 40` lines and `<= 4096` bytes.
   * Reject raw unified-diff headers (lines starting with `@@` followed by a space, matching `DIFF_HUNK_RE`), leading/trailing outer code-fence wrappers (when `detect_opening_fence` matches line 1 and `is_closing_fence` matches the final line), and non-whitespace ASCII control characters (bytes `< 0x20` other than `\t` and `\n`, plus `0x7f`).
6. **Code-fence injection defense (CommonMark §4.5 & [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md)):**
   * Compute `max_run`: the longest contiguous run of ASCII backtick (`` ` ``) characters anywhere in `normalized`.
   * Reject if `max_run >= 16` (degenerate/adversarial payload).
   * Choose `fence_len = max(3, max_run + 1)` and wrap with `fence + "suggestion\n" + normalized + "\n" + fence`, where `fence` is `fence_len` consecutive ASCII backticks (GitHub recognizes backtick fences of length `>= 3` for `suggestion`, not tilde `~~~` fences).
   * Assert using `crates/fabrica-core/src/markdown.rs` (`is_closing_fence`) that **no** line inside `normalized` closes the chosen opening fence. Because the dynamic fence strictly outnumbers every inner backtick run, inner Markdown or `<!-- fabrica:* -->` text can never break out of the suggestion block or spoof [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) markers.
   * Pass the final rendered comment body through the runner's four-layer `SecretRedactor` before submission.
7. **Fail-safe per-finding degradation:** If any rule (2)–(6) fails, drop only `suggested_code` for that finding, emit `review.suggestion_rejected` (`warn`) with a concrete `reason_code` (`side_not_right`, `out_of_diff_hunk`, `multi_hunk_span`, `file_line_out_of_bounds`, `empty_replacement`, `noop_replacement`, `span_too_large`, `payload_too_large`, `malformed_diff_or_fence_wrapper`, `control_char_or_excessive_backticks`), and still post the finding's inline `comment` (and optional prose `suggestion`) intact.

#### Stage 5a consumption: guarded deterministic peer-suggestion fast-path with automatic Copilot fallback

`GhClient::get_pr_review_threads` (`crates/fabrica-github/src/gh.rs`) extends its existing single paginated GraphQL `reviewThreads` query (zero extra API calls) to also select `startLine`, `diffSide`, `startDiffSide`, and `comments(first: 50) { nodes { commit { oid } } }`, hydrating new optional fields on `PrReviewThread` and `PrReviewThreadComment`.

A pure CommonMark §4.5 parser (`extract_github_suggestion_blocks` in `crates/fabrica-core/src/convergence.rs`, reusing `detect_opening_fence` and `is_closing_fence` from `crates/fabrica-core/src/markdown.rs`) extracts backtick-fenced `suggestion` blocks from review thread comments while ignoring fences nested inside outer code blocks or blockquotes.

When Stage 5a enters feedback handling (after enforcing `limits.max_review_rounds`), it evaluates two ordered paths:

##### Path A — Guarded deterministic fast-path (zero Stage 5a Copilot credits)

Attempted **if and only if every precondition below holds**:

1. `review.auto_apply_peer_suggestions` is `true` (default).
2. `checks.local_command` is configured (non-`null`) so auto-applied code is always verified deterministically before commit/push.
3. At least one actionable unresolved inline review thread exists, and **every** actionable unresolved thread satisfies all of:
   * `!thread.is_outdated`, `thread.path` is `Some` (relative path inside repo, no traversal, and **does not match any pattern in `merge.require_human_paths`**), `thread.line` is `Some`, `thread.diff_side == Some(DiffSide::Right)`, and `thread.start_diff_side.unwrap_or(DiffSide::Right) == DiffSide::Right`.
   * The thread contains a single actionable root comment (no follow-up discussion replies) whose author is a **trusted Fabrica peer agent** (`author != pr_author` and verified under [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) Tier 1 trusted pool identity—never untrusted external users, and **never human comments**, because human comments frequently combine suggestions with questions or conditional caveats that require Copilot reasoning).
   * The comment's `commit_id` (when present) matches `current_head_sha` (preventing stale-offset application).
   * `extract_github_suggestion_blocks(&comment.body)` yields **exactly one** valid non-empty suggestion block passing the size/control-character bounds above.
4. For every active `CHANGES_REQUESTED` review on the PR: the review author is a trusted Fabrica peer agent AND `review.body` contains **no** folded `## Findings` heading (ensuring no out-of-diff findings were folded into the top-level review body; any human `CHANGES_REQUESTED` review or folded `## Findings` routes to Path B).
5. All suggestion target ranges `(path, start_line..=line)` within each file are valid against the current local worktree files, produce a non-empty diff, and are **strictly non-overlapping**.

Execution when all preconditions hold:

* Apply all suggestions bottom-to-top per file (`apply_line_suggestions` in `crates/fabrica-core/src/convergence.rs`) inside the local worktree.
* Run `checks.local_command` once (honoring `limits.max_local_flake_retries` only on transient OS signal crashes, never invoking `ci_fix`).
* **If `checks.local_command` passes:**
  * Convert PR to Draft if `review.draft_pr_lifecycle: true` and `!live_detail.pr.is_draft`.
  * Commit cleanly (`fix(review): apply peer review suggestion(s) on PR #<pr>`), push the branch (push-before-marker ordering per [ADR 0003](./0003-stage-prompts-contracts-observability.md)), post itemized replies on each thread citing the commit SHA, resolve each thread via `resolveReviewThread`, post the summary comment with a canonical `<!-- fabrica:attempt v=1 type=feedback ... -->` marker (so fast-path rounds count against `limits.max_review_rounds`), emit `feedback.suggestions_auto_applied` and `feedback.completed` (`auto_applied: true`), re-apply `needs-review` (promoting immediately to Ready only if `review.wait_for_ci: false`), and return to Stage 1—spending **zero** Stage 5a Copilot credits.
* **If `checks.local_command` fails (or any precondition above fails):**
  * Revert all uncommitted worktree changes cleanly (`git checkout -- .`, leaving `HEAD` untouched), emit `feedback.suggestions_fast_path_fallback` with a concrete `reason_code`, and proceed transparently into **Path B**.

##### Path B — High-precision hints to Stage 5a Copilot CLI (universal fallback & all human reviews)

Whenever Path A is disabled, skipped, or falls back, `build_stage5a_feedback_entries` formats every thread's exact line range (`path:start_line-line` when `start_line` is present, plus `side`) and preserves parsed ```` ```suggestion ```` blocks verbatim inside `review_threads` (within the existing `comments_bytes` budget). Stage 5a Copilot evaluates every peer and human suggestion with full repository and ADR context, deciding `implemented`, `declined`, or `deferred` per [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0003](./0003-stage-prompts-contracts-observability.md).

### 4. Configuration, port contracts, and additive telemetry

#### Backward-compatible `.fabrica/config.yml` (`version: 1`) extensions

```yaml
review:
  wait_for_ci: true                  # Existing (ADR 0002)
  required_approvals: 1              # Existing (ADR 0002)
  draft_pr_lifecycle: true           # Open PRs as Draft until CI passes (when wait_for_ci: true) and convert to Draft during Stage 5 rework
  request_human_reviewers: all       # all (Stage 6a handoff + Stage 4/5 PR escalations) | handoff_only | off
  auto_apply_peer_suggestions: true  # Guarded deterministic fast-path for trusted peer ```suggestion blocks when checks.local_command passes
```

All three keys default via `#[serde(default)]` in `ReviewConfig` (`crates/fabrica-core/src/config.rs`), requiring zero edits to existing `.fabrica/config.yml` files.

#### Crate boundary map ([ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

| Crate (Kind)                        | Additions                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
|-------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core` (`Contract`)         | `ReviewConfig` fields + `HumanReviewRequestMode` enum; `AgentPullRequest.node_id` / `is_draft` and `CreatedPullRequest.node_id` / `is_draft`; `DraftTransitionOutcome` and `ReviewRequestOutcome` DTOs; `AgentGitHubPort` methods (`create_pull_request(..., draft: bool)`, `mark_pr_ready_for_review`, `convert_pr_to_draft`, `request_pr_reviewers`); `ReviewFinding.suggested_code`; per-hunk `DiffLineMap` validation; fence-safe `format_github_suggestion_block`, `extract_github_suggestion_blocks`, and `apply_line_suggestions`; updated `is_peer_pr_candidate_for_tier2` / `is_interrupted_peer_review` (`!pr.is_draft`) and `should_promote_draft_pr_in_tier1c`; `PrReviewThread` range/side/commit fields; additive telemetry event constants. |
| `fabrica-github` (`Implementation`) | Deserialize `node_id` and `draft` on `GhPullRequest`/`GhCreatedPullRequest`; `draft: bool` + Free-plan HTTP `422` retry fallback on `create_pull_request`; GraphQL `markPullRequestReadyForReview` and `convertPullRequestToDraft`; REST `POST /pulls/{pr}/requested_reviewers` allowing `[403, 404, 422]`; extended `get_pr_review_threads` GraphQL selection.                                                                                                                                                                                                                                                                                                                                                                                            |
| `fabrica-agent` (`Implementation`)  | Stage 1 Tier 1a stale-claim release on Draft PRs and Tier 1c zero-worktree Draft -> Ready promotion; Stage 3 Draft PR opening; Stage 4 worktree-backed `suggested_code` validation and escalation review request; Stage 5 Draft rework transitions, guarded deterministic peer-suggestion fast-path with worktree reset/fallback, and escalation review request; Stage 6a Ready guarantee and `handoff_for_human_merge` review request.                                                                                                                                                                                                                                                                                                                    |
| `fabrica-runner` (`Binary`)         | `fabrica doctor` advisory warning when `review.draft_pr_lifecycle: true` and `.github/workflows/*.y*ml` references `ready_for_review` or `pull_request.draft`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |

#### Additive NDJSON telemetry (`telemetry_schema_version: 1`)

* `pr.draft_state_changed` (`info`): `from` (`draft` | `ready`), `to` (`ready` | `draft`), `reason` (`ci_passed` | `stage5_rework` | `stage5_push_no_ci_wait` | `stage6_entry`), `head_sha`.
* `pr.draft_unsupported` (`warn`, once per runner process per repo): `operation` (`create_draft` | `convert_to_draft` | `mark_ready`), `status_code`, `details`.
* `pr.review_requested` (`info`): `reviewer`, `context` (`stage6_handoff` | `stage5_escalation` | `stage4_escalation`).
* `pr.review_request_skipped` (`info`): `reviewer`, `reason` (`pr_author` | `bot_actor` | `already_approved_head` | `disabled_by_config` | `no_human_resolved`), `context`.
* `pr.review_request_failed` (`warn`): `reviewer`, `status_code`, `reason`, `context`.
* `review.suggestion_rejected` (`warn`): `path`, `line`, `end_line`, `reason_code`.
* `feedback.suggestions_auto_applied` (`info`): `applied_count`, `thread_ids`, `commit_sha`, `local_check_duration_ms`.
* `feedback.suggestions_fast_path_fallback` (`info`): `reason_code`, `details`.
* Additive optional boolean `auto_applied` on `feedback.completed` (`true` for Path A fast-path, `false` for Path B Copilot).

## Alternatives considered

### 1. Open PRs as Ready in Stage 3 and convert to Draft only during Stage 5 rework

Opening PRs Ready and converting to Draft only on Stage 5 rework avoids a Tier 1c Draft -> Ready promotion step on the happy path. We rejected this because `CODEOWNERS` review-request notifications fire immediately on initial Ready PR creation—before remote CI has passed—creating noisy notifications for PRs that immediately fail CI and enter Stage 5b. Opening as Draft when `review.wait_for_ci: true` and promoting once CI passes eliminates premature notifications while adding zero duplicate CI runs on standard `on: pull_request` workflows.

### 2. Replace `needs-review` completely with Draft/Ready state

Using Draft vs. Ready alone as the Stage 1 Tier 2 discovery signal would remove one label from the workflow. We rejected replacing `needs-review` because Ready PRs exist in multiple non-reviewable states (peer-approved awaiting Stage 6 merge, awaiting Stage 6a human merge sign-off, awaiting Stage 5a rework on GitHub Free private repos without Draft support, and unrelated human-authored PRs), and multi-approval pools (`review.required_approvals > 1`) require `needs-review` to stay active until full peer quorum is reached.

### 3. Let Tier 2 peer agents promote authored Draft PRs once CI turns green

Allowing any idle peer in Tier 2 to call `markPullRequestReadyForReview` on another agent's green Draft PR would avoid waiting for the author's next Stage 1 poll when the author is busy with a second issue (`max_active_issues_per_agent > 1`). We rejected peer-initiated promotion because it breaks [ADR 0002](./0002-issue-agent-lifecycle.md)'s single-writer PR ownership boundary, introduces races against an author entering Stage 5 rework, and would silently un-draft PRs that a human manually converted to Draft.

### 4. Repurpose existing `ReviewFinding.suggestion` directly as raw replacement code

Converting the existing `ReviewFinding.suggestion: Option<String>` field into a ```` ```suggestion ```` payload avoids adding a new JSON field. We rejected repurposing it because `suggestion` is already specified in [ADR 0003](./0003-stage-prompts-contracts-observability.md) and tested in `crates/fabrica-core` as free-form prose (`"Optional code or design remediation"`). Adding optional `suggested_code: Option<String>` preserves 100% backward compatibility within `schema_version: 1` while separating prose guidance from exact drop-in replacement lines.

### 5. Auto-apply human ```` ```suggestion ```` blocks deterministically without Copilot (or never auto-apply any suggestions)

Two opposite extremes were weighed for Stage 5a:

* **Auto-applying human suggestions without Copilot:** Rejected because human reviewers frequently attach questions, caveats, or alternative options alongside a ```` ```suggestion ```` block; blindly committing and resolving the thread without reading and replying to the human's prose degrades collaboration.
* **Hints-only (always spawning Stage 5a Copilot):** Rejected as the sole path because it leaves unambiguous mechanical peer-agent fixes (typos, clippy lints, single-line guards) paying full Stage 5a Copilot latency and AI credit costs even when `checks.local_command` can verify the exact diff deterministically in seconds. Restricting Path A strictly to trusted peer-agent single-hunk suggestions verified by `checks.local_command`, with automatic reset and fallback to Path B Copilot hints for all human reviews and any failed precondition/check, captures both safety and cost savings.

### 6. Use GitHub's UI/GraphQL remote commit-suggestion API instead of local worktree commits

Committing suggestions remotely through GitHub's web/GraphQL API would bypass local Git operations. We rejected remote suggestion commits because they bypass `checks.local_command` pre-push verification ([ADR 0002](./0002-issue-agent-lifecycle.md)), create one commit per suggestion instead of a single clean Conventional Commit, and cannot be rolled back atomically before pushing if local checks fail.

## Consequences

### Positive

* **Cleaner human signal and safer PR queues:** Draft PRs suppress premature `CODEOWNERS` notifications and natively block accidental merges while initial CI or Stage 5 rework is in flight, without doubling CI runs on standard `on: pull_request` workflows.
* **Native GitHub inbox visibility for humans:** Reserved-path Stage 6a handoffs and Stage 4/5 PR escalations land directly in the resolved human owner's GitHub **Review requests** inbox while failing open gracefully for self-authored or non-collaborator edge cases.
* **Lower Stage 5a token/credit spend and faster turnaround on mechanical fixes:** Stage 4 peers emit validated, fence-safe native GitHub ```` ```suggestion ```` blocks that humans can commit in one click and that Stage 5a applies deterministically at zero AI credit cost whenever trusted peer suggestions pass `checks.local_command`, falling back transparently to high-precision Copilot hints on any complexity or failure.
* **Zero new GitHub App scopes and zero breaking config changes:** All REST and GraphQL operations use [ADR 0006](./0006-github-app-agent-identities.md)'s existing `pull_requests: write` permission, existing `.fabrica/config.yml` files continue working unchanged, and GitHub Free private repos degrade gracefully.

### Trade-offs and operational considerations

* **Tier 1c promotion latency when `max_active_issues_per_agent > 1`:** When an authoring agent opens a Draft PR and immediately begins a long Stage 3 session on a second issue, Draft -> Ready promotion waits until the author returns to Stage 1 Tier 1c. Teams prioritizing minimum Stage 4 pickup latency over Draft suppression during multi-issue concurrency can set `review.draft_pr_lifecycle: false`.
* **Workflow compatibility for custom CI triggers:** Downstream repositories using `if: !github.event.pull_request.draft` or explicit `ready_for_review` triggers must either adopt standard `on: pull_request` triggers or set `review.draft_pr_lifecycle: false`; `fabrica doctor` surfaces this proactively.
* **Prompt template reserved path:** Updating `crates/fabrica-core/prompts/review.md` and `crates/fabrica-core/prompts/feedback.md` during implementation touches `merge.require_human_paths` and will intentionally route through the Stage 6 human merge gate.
* **Deferred extensions:** Team-slug review requests (`team_reviewers`), multi-file atomic suggestion bundles across separate comments, and remote GitHub suggestion-commit APIs are explicitly deferred as out of scope for this minimal immediately-consumable slice.

## Follow-up decisions

Recommended implementation sequence:

1. **Draft PR lifecycle and `requested_reviewers` (`fabrica-core`, `fabrica-github`, `fabrica-agent`, `fabrica-runner`):**
   * Add `ReviewConfig` fields (`draft_pr_lifecycle`, `request_human_reviewers`, `auto_apply_peer_suggestions`), `AgentPullRequest`/`CreatedPullRequest` `node_id` & `is_draft`, `DraftTransitionOutcome`, `ReviewRequestOutcome`, and `AgentGitHubPort` methods.
   * Implement REST `draft` + Free-plan `422` fallback, GraphQL `markPullRequestReadyForReview`/`convertPullRequestToDraft`, and REST `request_pr_reviewers` in `fabrica-github`.
   * Wire Stage 1 Tier 1a/1c/2, Stage 3, Stage 4 escalation, Stage 5 rework/escalation, Stage 6a handoff/merge, and `fabrica doctor` workflow trigger advisory checks.
2. **Stage 4 ```` ```suggestion ```` blocks and Stage 5a fast-path/hints (`fabrica-core`, `fabrica-github`, `fabrica-agent`):**
   * Add `ReviewFinding.suggested_code`, per-hunk `DiffLineMap` tracking, worktree file-slice validation, CommonMark §4.5 fence-safe formatter/parser, and bottom-to-top `apply_line_suggestions` in `fabrica-core`.
   * Extend `GhClient::get_pr_review_threads` GraphQL query with `startLine`, `diffSide`, `startDiffSide`, and `comments.nodes.commit { oid }`.
   * Wire Stage 4 validation before `review_wt.cleanup()`, Stage 5a Path A deterministic fast-path with reset/fallback to Path B hints, and prompt updates in `crates/fabrica-core/prompts/review.md` and `feedback.md`.
