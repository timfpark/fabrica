---
title: "ADR 0021: Server-Enforced Governance via Repository Rulesets and Scoped CODEOWNERS Parity"
description: Defines reserved-path-only .github/CODEOWNERS parity with merge.require_human_paths, recommended ~DEFAULT_BRANCH Repository Rulesets, GitHub plan/tier audit semantics, refs/fabrica/locks/* compatibility, mandatory fabrica doctor governance enforcement, and opt-in fabrica init scaffolding
author: Tim Park
ms.date: 2026-12-15
ms.topic: concept
subsystems:
  - repo
  - agent
  - config
  - tools
keywords:
  - adr
  - repository rulesets
  - codeowners
  - governance
  - branch protection
  - require_human_paths
  - fabrica doctor
  - fabrica init
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-15); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (pairs client-side Stage 6 `merge.require_human_paths` with server-enforced scoped `.github/CODEOWNERS` parity, adds `.github/CODEOWNERS` to the default reserved-path set, and mandates server-enforced parity and Ruleset verification without `advisory`/`off` opt-out modes), [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (adds opt-in `.github/CODEOWNERS` scaffolding and Repository Ruleset recipe/provisioning flags to `fabrica init` and always-enforced, tier-aware governance verification to `fabrica doctor`), and [ADR 0006](./0006-github-app-agent-identities.md) (codifies the least-privilege invariant prohibiting `administration` permissions and `~DEFAULT_BRANCH` ruleset bypasses on per-agent GitHub Apps while preserving autonomous `[bot]` peer review via reserved-path-only `CODEOWNERS`); amended 2026-12-15 to align fatal `codeowners_parity` and `rulesets_audit` failures in `fabrica run` preflight and `fabrica doctor` with [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (exit `1`).
* Subsystems: `repo`, `agent`, `config`, `tools`
* **Reserved-path-only `.github/CODEOWNERS` parity (with self-protection and same-revision online owner validation):** Adopting repositories enforce `merge.require_human_paths` server-side by committing a canonical `.github/CODEOWNERS` scoped *exclusively* to `merge.require_human_paths` plus `/.github/CODEOWNERS` (added to `MergeConfig::default()` and starter `.fabrica/config.yml`) with human owners (`@user` or `@org/team`) and no catch-all `*` rule. Routine feature PRs match zero `CODEOWNERS` entries and remain autonomously mergeable after peer `[bot]` approval ([ADR 0006](./0006-github-app-agent-identities.md)), while any PR touching reserved governance paths requires a human Code Owner `APPROVED` review covering the reviewed diff server-side (paired with [ADR 0002](./0002-issue-agent-lifecycle.md)'s separate client-side exact-`headRefOid` check in Stage 6). Pure-Rust local parity verification in `fabrica-core::governance` proves structural coverage over a decidable `.gitignore`-subset pattern AST under last-match-wins semantics (including later ownerless un-owning overrides, failing closed on indeterminate patterns) corroborated against tracked files (`git ls-files`). When online, `fabrica doctor` reports effective-ownership `PASS` only after verifying both structural coverage and GitHub owner existence/repository write access (`GET /repos/{owner}/{repo}/codeowners/errors?ref=<default_branch_sha>`) against the **same resolved default-branch commit SHA** (reporting local candidate parity separately when `--config` or local working-tree edits diverge, and failing closed whenever matching revision provenance cannot be established).
* **Canonical `~DEFAULT_BRANCH` Repository Ruleset (`fabrica-default-branch`) with [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) Check Run compatibility:** Fabrica recommends a single default-branch Ruleset (`target: "branch"`, `include: ["~DEFAULT_BRANCH"]`) enforcing `deletion`, `non_fast_forward`, `pull_request` (`required_approving_review_count` aligned with `review.required_approvals`, `dismiss_stale_reviews_on_push: true`, `require_code_owner_review: true`, `require_last_push_approval: true`, `required_review_thread_resolution: true`, and `allowed_merge_methods` aligned with `merge.strategy`), `required_linear_history` when `merge.strategy != merge`, `required_status_checks` (with `integration_id: null` on any `fabrica/*` checks such as `fabrica/human-merge-gate` so multi-App agent pools never deadlock on a single App ID), and optional Enterprise-organization `commit_message_pattern` (RE2 Conventional Commits regex on `~DEFAULT_BRANCH` only—never `~ALL`, so Stage 5c `git merge origin/<default>` commits on feature branches are not blocked).
* **`refs/fabrica/locks/*` compatibility and least-privilege agent App boundary:** GitHub Repository Rulesets only target `refs/heads/*` (`branch`), `refs/tags/*` (`tag`), or pushed objects (`push`), so repo-wide and org-wide branch/tag rulesets (even `~ALL`) never interfere with `refs/fabrica/locks/backlog` ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)), `refs/fabrica/locks/runner/*` ([ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)), or `refs/fabrica/locks/security_review` ([ADR 0015](./0015-periodic-security-review-workflow-topology.md)), and conversely Rulesets cannot target `refs/fabrica/*` directly. Lock refs remain protected by `contents: write`. Per-agent GitHub Apps ([ADR 0006](./0006-github-app-agent-identities.md)) MUST NOT hold `administration: write` and MUST NOT be listed in `~DEFAULT_BRANCH` `bypass_actors`; baseline agent App manifests remain unchanged.
* **Always-enforced, plan-aware verification in `fabrica doctor` (and `./tools/check`) + opt-in `fabrica init` scaffolding:** `codeowners_parity` and `rulesets_audit` are **always enforced** (no `advisory` or `off` opt-out modes in `.fabrica/config.yml`), exiting with code `1` on core parity, missing/misconfigured default-branch Ruleset, or unsupported GitHub Free private-repo plan failures while keeping Enterprise-only rules like `commit_message_pattern` optional. `fabrica doctor` audits effective branch rules using paginated `GET /repos/{owner}/{repo}/rules/branches/{default_branch}` (`contents: read`), performs deep ruleset inspection by paginating `GET /repos/{owner}/{repo}/rulesets?includes_parents=true` and fetching per-ID details via `GET /repos/{owner}/{repo}/rulesets/{ruleset_id}?includes_parents=true` (distinguishing omitted `bypass_actors`—returned only to callers with ruleset write access—from an explicit empty list), and validates effective `CODEOWNERS` ownership online by pairing `.github/CODEOWNERS` structural coverage with `GET /repos/{owner}/{repo}/codeowners/errors?ref=<default_branch_sha>` on the same resolved default-branch commit SHA (with `--offline` for local-only structural checks). `fabrica init` adds opt-in `--codeowners-owner` / `--sync-codeowners` scaffolding (managed `# fabrica:codeowners:start`/`end` block, never inventing placeholder owners) plus operator-only `--print-ruleset` and `--provision-ruleset`.
* **Scoped independently of commit signing and Merge Queue:** Decomposed from `#228`, this ADR settles server-enforced Rulesets and scoped `CODEOWNERS` parity while leaving GitHub App cryptographic commit signing (`required_signatures` / GraphQL `createCommitOnBranch`, tracked in `#439`) and GitHub Merge Queue orchestration (tracked in `#226`) to separate records.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) introduced `merge.require_human_paths` in `.fabrica/config.yml` so autonomous agents cannot self-modify factory policy, prompt templates, CI workflows, or verification gates without explicit human sign-off. On `main`, however, that boundary is enforced almost entirely client-side:

* `evaluate_human_merge_gate` (`crates/fabrica-core/src/completion.rs`) matches PR changed paths against `merge.require_human_paths` (`.fabrica/**`, `.github/workflows/**`, `.github/instructions/**`, `**/AGENTS.md`, `tools/check`, `tools/tests/**`, `crates/fabrica-core/prompts/**`, `deploy/**` in this repository) and checks for the `require-human-merge` label.
* Stage 6 (`crates/fabrica-agent/src/stage6_7.rs`) stops before `gh pr merge` and hands off to a human unless an authorized human `APPROVED` review is pinned to `headRefOid`.
* Apart from `.github/workflows/**`—which GitHub rejects server-side for App tokens lacking `workflows: write`—GitHub itself does not enforce `merge.require_human_paths`. A buggy or outdated runner, a misconfigured local override, or a misused agent installation token could merge changes to `.fabrica/config.yml`, `crates/fabrica-core/prompts/**`, `tools/check`, or `AGENTS.md` using only a peer bot approval.

Meanwhile, [ADR 0006](./0006-github-app-agent-identities.md) noted an important GitHub platform constraint: GitHub App `[bot]` accounts cannot be listed in `CODEOWNERS` or belong to GitHub Teams, so a repository with a global catch-all `* @team` `CODEOWNERS` rule and `require_code_owner_review: true` blocks peer bots from approving routine feature PRs. Flipping that constraint into a deliberate design invariant—scoping `.github/CODEOWNERS` *exclusively* to reserved human-merge paths and pairing it with a `~DEFAULT_BRANCH` Repository Ruleset—closes the server-side governance gap without sacrificing autonomous convergence on routine PRs.

Decomposed from `#228` so governance is settled independently of GitHub App commit signing, this ADR resolves three concrete questions grounded in the implemented `fabrica-core`, `fabrica-github`, `fabrica-runner`, and `tools/check` surfaces:

1. How `fabrica init`, `fabrica doctor`, and `./tools/check` scaffold and verify scoped `.github/CODEOWNERS` parity with `merge.require_human_paths` while guarding against catch-all `*` rules and self-deletion bypasses.
2. Which native Repository Ruleset rules Fabrica recommends, audits, and optionally provisions—including compatibility with [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) `fabrica/*` Check Runs, Stage 5c default-branch sync, and `refs/fabrica/locks/*` distributed Git-ref leases.
3. How GitHub plan/tier limitations (Free public, Free private, Pro, Team, Enterprise) are handled under mandatory enforcement so core server-side rules fail fast (exit code `1`) while Enterprise-only rules remain optional.

## Decisions

### 1. Scoped `.github/CODEOWNERS` parity with `merge.require_human_paths`

#### Canonical location and self-protection invariant ([ADR 0002](./0002-issue-agent-lifecycle.md) amendment)

GitHub resolves `CODEOWNERS` across three locations in precedence order: `.github/CODEOWNERS`, root `CODEOWNERS`, and `docs/CODEOWNERS`. Fabrica standardizes on **`.github/CODEOWNERS`**:

1. **Highest precedence prevents shadowing:** Placing the file at `.github/CODEOWNERS` prevents an unreviewed PR from creating a higher-precedence `.github/CODEOWNERS` that silently overrides a root `CODEOWNERS` or `docs/CODEOWNERS`.
2. **Mandatory self-protection:** GitHub enforces Code Owner review on edits to `.github/CODEOWNERS` itself **only when `.github/CODEOWNERS` is matched by an owned rule inside `.github/CODEOWNERS`**. Without self-protection, an agent could delete or empty `.github/CODEOWNERS` in one peer-approved PR and modify `.fabrica/**` in the next.
   * `MergeConfig::default()` (`crates/fabrica-core/src/config.rs`) and the starter `.fabrica/config.yml` template (`crates/fabrica-core/templates/config.yml`) add `.github/CODEOWNERS` alongside `.fabrica/**` and `.github/workflows/**`.
   * Every scaffolded or audited `.github/CODEOWNERS` MUST cover `/.github/CODEOWNERS` with at least one human owner.
   * Existing `.fabrica/config.yml` files that omit `.github/CODEOWNERS` remain syntactically valid (zero config-parse errors); `fabrica doctor` enforces self-protection and emits `FAIL` (exit code `1`) until `.github/CODEOWNERS` is included and covered.
3. **Duplicate-file prohibition:** If a repository contains both `.github/CODEOWNERS` and a shadowed `CODEOWNERS` or `docs/CODEOWNERS`, `fabrica doctor` emits `FAIL` (exit code `1`) identifying the shadowed file so ambiguous ownership files cannot persist.

#### Preserving autonomous `[bot]` peer review

When `require_code_owner_review: true` is active on the default branch:

* PRs touching **zero** paths matched by `.github/CODEOWNERS` require **zero** Code Owner approvals; distinct non-author peer GitHub App `[bot]` `APPROVED` reviews satisfy `required_approving_review_count` and merge autonomously in Stage 6.
* PRs touching **one or more** paths matched by `.github/CODEOWNERS` require at least one `APPROVED` review from a listed human owner (with explicit repository write access) covering the reviewed diff. Paired with `dismiss_stale_reviews_on_push: true` (which dismisses stale approvals when a push changes the PR diff or the merge base introduces new changes) and `require_last_push_approval: true` (which requires non-pusher approval of the most recent reviewable push), GitHub enforces Stage 6's reserved-path gate server-side even if the runner is misconfigured. Note that GitHub's native ruleset guarantee is **diff-based / reviewable-push protection**, not an exact-SHA `headRefOid` pin (for example, a new head commit with an unchanged diff does not dismiss a prior approval); accordingly, [ADR 0002](./0002-issue-agent-lifecycle.md)'s Stage 6 verification of an authorized human `APPROVED` review pinned to the exact PR `headRefOid` remains a separate, complementary exact-head invariant enforced by the runner.
* Catch-all rules (`*`, `/*`, `/**`, `**`, `**/*`) require human approval on every PR and deadlock autonomous `[bot]` convergence. `fabrica doctor` emits an explicit `WARN` whenever a catch-all owned rule is detected.
* Owners MUST be human GitHub handles (`@username`) or organization teams (`@org/team`, on organization repositories only; personal repositories cannot use teams and must list `@username` handles). Listing a `[bot]` login (`@foo[bot]`) is invalid in GitHub `CODEOWNERS` and is flagged by `fabrica doctor`. Because GitHub silently skips nonexistent users/teams or owners lacking explicit repository `write` permission (including secret teams or teams without direct repository `write` even if individual members hold `write`), local syntax validation alone cannot prove effective ownership; Section 4 pairs local structural parity with online validation via GitHub's `CODEOWNERS` errors endpoint.

#### Deterministic `globset` to `CODEOWNERS` translation

`evaluate_human_merge_gate` (`crates/fabrica-core/src/completion.rs`) compiles `merge.require_human_paths` using `globset::GlobBuilder::new(&pat).literal_separator(false)` over normalized repo-relative paths without a leading `/`, whereas GitHub `CODEOWNERS` uses a subset of `.gitignore` pattern rules. `fabrica-core::governance` defines deterministic translation rules for scaffolding:

| `merge.require_human_paths` (`globset`) | Canonical `.github/CODEOWNERS` pattern | Notes                                                                                 |
|-----------------------------------------|----------------------------------------|---------------------------------------------------------------------------------------|
| `.fabrica/**`                           | `/.fabrica/`                           | Trailing `/` anchors to root and matches all nested files recursively (unlike `/*`)   |
| `.github/workflows/**`                  | `/.github/workflows/`                  | Covers all workflow definitions under `.github/workflows/`                            |
| `.github/CODEOWNERS`                    | `/.github/CODEOWNERS`                  | Root-anchored exact file self-protection                                              |
| `tools/check`                           | `/tools/check`                         | Root-anchored exact file; leading `/` avoids matching `sub/tools/check`               |
| `**/AGENTS.md`                          | `**/AGENTS.md`                         | Matches `AGENTS.md` at repository root and at any nested directory depth              |
| `crates/fabrica-core/prompts/**`        | `/crates/fabrica-core/prompts/`        | Root-anchored recursive directory rule                                                |
| `*.ext` (no `/`, single `*`)            | `*.ext`                                | Matches at any depth in both `globset` (`literal_separator(false)`) and `CODEOWNERS`  |
| `{a,b}`, `[a-z]`, or `!negation`        | *(rejected for auto-translation)*      | Unsupported in GitHub `CODEOWNERS`; emit diagnostic requiring explicit expanded rules |

#### Sound structural parity verification (`fabrica-core::governance`)

Because `CODEOWNERS` evaluates rules with **last-match-wins** semantics—and a later pattern with **no owners** (for example `/.fabrica/public/`) explicitly **un-owns** previously matched files—neither a textual line-presence check nor fixed representative probe paths are sound. For example, an owned `/.fabrica/` followed by an ownerless `/.fabrica/public/` would pass both arbitrary synthetic probes (such as `.fabrica/__fabrica_probe__`) and a tracked-file check whenever `.fabrica/public/` is currently empty, while leaving any future file under `.fabrica/public/` un-owned.

`fabrica-core::governance` therefore implements a pure, I/O-free `CODEOWNERS` parser and **structural coverage verifier** for local syntactic/structural parity (distinct from online effective-ownership verification in Section 4):

1. **Parse `.github/CODEOWNERS`:** Strip comment lines (`# ...`) and blank lines, handle inline comments and backslash-escaped spaces (`path\ with\ spaces`), parse each rule's pattern and owner tokens (preserving empty-owner un-owning resets in file order), and flag syntax anomalies (`[bot]` owners, malformed tokens, unsupported `!`/`[...]`/`{...}` syntax, catch-all `*` rules).
2. **Subset inclusion invariant:** Structural parity requires `merge.require_human_paths ∪ {.github/CODEOWNERS} ⊆ owned(CODEOWNERS)` over *all* possible repository paths (existing and future). Additional non-catch-all human rules (for example `/security/ @org/security`) are explicitly allowed so teams can protect extra directories without forcing them into `.fabrica/config.yml`.
3. **Structural coverage verification over the decidable pattern subset (fail-closed on indeterminate):**
   * Normalize each reserved pattern `R` in `merge.require_human_paths ∪ {.github/CODEOWNERS}` and each `CODEOWNERS` rule `(P_i, owners_i)` into a canonical path-pattern AST covering the supported `.gitignore`/glob forms (exact root-anchored files `/a/b`, root-anchored recursive directory prefixes `/dir/`, root-anchored single-level directory globs `/dir/*`, recursive basename/suffix patterns `**/name`, `**/sub/path`, `*.ext`, unanchored `name`/`dir/`, and catch-all `*`).
   * **Positive coverage & last-match-wins override proof:** Prove structurally that for every reserved pattern `R`, the union of owned rules covers `R` (`R ⊆ ⋃ owned_rules`) **and** that for every subsequent ownerless reset rule `U_j` (`owners_j = ∅`) whose language intersects `R` (`R ∩ U_j ≠ ∅`, such as `/.fabrica/` followed by ownerless `/.fabrica/public/`), either no such intersection exists or later owned rules `O_k` (`k > j`) structurally re-cover the entire carved-out region `R ∩ U_j`. Unrepaired intersections fail parity immediately (`UncoveredByOverride`) even when no tracked files currently match `U_j`.
   * **Fail-closed `IndeterminateCoverage`:** Whenever a reserved pattern `R` or an intersecting `CODEOWNERS` rule falls outside the decidable structural subset (for example arbitrary multi-wildcard mid-path globs, `?`, character classes, or complex combinations whose set-difference cannot be decided conclusively), the verifier MUST NOT report `PASS`; it emits an explicit `IndeterminateCoverage` diagnostic (`FAIL` with exit code `1`) naming the unprovable pattern(s) so maintainers simplify or expand them.
4. **Tracked repository file corroboration (`git ls-files`):** As a defense-in-depth second pass, evaluate every tracked repository path matched by `evaluate_human_merge_gate`'s `globset` matcher for `merge.require_human_paths ∪ {.github/CODEOWNERS}` under last-match-wins `CODEOWNERS` evaluation to surface concrete uncovered file paths in diagnostics.
5. **Local syntactic/structural parity vs. online effective ownership:** Because offline analysis cannot verify whether a syntactically valid `@user` or `@org/team` exists, is visible, and holds explicit repository `write` permission on GitHub, `fabrica-core::governance` reports **syntactic/structural parity** only; full effective-ownership verification requires online `fabrica doctor` validation proving both structural coverage and zero `GET /repos/{owner}/{repo}/codeowners/errors?ref=<default_branch_sha>` errors against the same resolved default-branch commit SHA (Section 4).

#### Managed block format for `fabrica init`

When `fabrica init` scaffolds or syncs `.github/CODEOWNERS`, it wraps generated entries in deterministic comment markers so repository maintainers can place custom rules outside the block without merge conflicts:

```text
# fabrica:codeowners:start
# Managed by `fabrica init` — mirrors merge.require_human_paths in .fabrica/config.yml.
# Do NOT add a catch-all `*` rule here; global ownership blocks autonomous [bot] peer review.
/.fabrica/ @timfpark
/.github/CODEOWNERS @timfpark
/.github/workflows/ @timfpark
/.github/instructions/ @timfpark
**/AGENTS.md @timfpark
/tools/check @timfpark
/tools/tests/ @timfpark
/crates/fabrica-core/prompts/ @timfpark
/deploy/ @timfpark
# fabrica:codeowners:end
```

### 2. Recommended Repository Ruleset (`fabrica-default-branch`) and ADR 0020 Check Run integration

Fabrica recommends a single branch Repository Ruleset named `fabrica-default-branch` targeting `"~DEFAULT_BRANCH"` (aligned with [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)'s generalized default-branch detection rather than hardcoded `refs/heads/main`).

#### Rule-by-rule contract

| Ruleset rule                | Recommended configuration                                                                                         | Fabrica alignment & rationale                                                                                                                                                                                                                       | Plan availability                                             |
|-----------------------------|-------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|---------------------------------------------------------------|
| `deletion`                  | Enabled                                                                                                           | Prevents accidental deletion of the default branch                                                                                                                                                                                                  | Public (all plans); Private: Pro / Team / Enterprise          |
| `non_fast_forward`          | Enabled                                                                                                           | Blocks force-pushes to the default branch                                                                                                                                                                                                           | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request`              | `required_approving_review_count` = `review.required_approvals` (`1` or `2`)                                      | Enforces non-author peer approval server-side; peer `[bot]` Apps satisfy this on routine PRs                                                                                                                                                        | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request` (sub-option) | `dismiss_stale_reviews_on_push: true`                                                                             | Dismisses prior peer/human approvals whenever a push changes the PR diff (or the merge base introduces new changes); diff-based rather than exact-SHA, so Stage 6 retains [ADR 0002](./0002-issue-agent-lifecycle.md)'s explicit `headRefOid` check | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request` (sub-option) | `require_code_owner_review: true`                                                                                 | Server-side enforcement of scoped `.github/CODEOWNERS` on reserved paths while leaving routine PRs autonomous                                                                                                                                       | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request` (sub-option) | `require_last_push_approval: true`                                                                                | Requires approval from someone other than the actor who made the most recent reviewable push (Stage 4/5 separation of duties; complementary to Stage 6's exact-`headRefOid` check)                                                                  | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request` (sub-option) | `required_review_thread_resolution: true`                                                                         | Matches Stage 5a `resolveReviewThread` and Stage 4 folding `non_blocking` notes into the top-level summary on `APPROVE`                                                                                                                             | Public (all plans); Private: Pro / Team / Enterprise          |
| `pull_request` (sub-option) | `allowed_merge_methods`: `[<merge.strategy>]`                                                                     | Enforces `.fabrica/config.yml` `merge.strategy` (`["squash"]`, `["merge"]`, or `["rebase"]`) server-side                                                                                                                                            | Public (all plans); Private: Pro / Team / Enterprise          |
| `required_linear_history`   | Enabled when `merge.strategy` is `squash` or `rebase`; **omitted** for `merge`                                    | Prevents non-linear merge commits on `<default>` when linear history is configured                                                                                                                                                                  | Public (all plans); Private: Pro / Team / Enterprise          |
| `required_status_checks`    | Repo CI checks + optional [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) `fabrica/*` checks | Enforces CI and optional `fabrica/human-merge-gate` / `fabrica/local-check` / `fabrica/test-validity` on `head_sha` (MUST use `integration_id: null` for `fabrica/*`)                                                                               | Public (all plans); Private: Pro / Team / Enterprise          |
| `commit_message_pattern`    | Optional (`~DEFAULT_BRANCH` only, `squash`/`rebase` only): RE2 Conventional Commit                                | Mirrors `tools/check` `CONVENTIONAL_COMMIT_REGEX` server-side on default-branch squash/rebase subjects                                                                                                                                              | Enterprise organizations only (GHEC / GHES; public & private) |

#### Canonical `fabrica-default-branch` Ruleset JSON recipe

`fabrica init --print-ruleset` generates the following deterministic payload for `POST /repos/{owner}/{repo}/rulesets` (values derived from `.fabrica/config.yml` `review.required_approvals` and `merge.strategy`, plus optional `--required-check` and `--include-conventional-commits` flags):

```json
{
  "name": "fabrica-default-branch",
  "target": "branch",
  "enforcement": "active",
  "bypass_actors": [],
  "conditions": {
    "ref_name": {
      "include": ["~DEFAULT_BRANCH"],
      "exclude": []
    }
  },
  "rules": [
    { "type": "deletion" },
    { "type": "non_fast_forward" },
    { "type": "required_linear_history" },
    {
      "type": "pull_request",
      "parameters": {
        "required_approving_review_count": 1,
        "dismiss_stale_reviews_on_push": true,
        "require_code_owner_review": true,
        "require_last_push_approval": true,
        "required_review_thread_resolution": true,
        "allowed_merge_methods": ["squash"]
      }
    }
  ]
}
```

When `--required-check <context>` is supplied (repeatable), `fabrica init` appends a `required_status_checks` rule (`strict_required_status_checks_policy: true`, `do_not_enforce_on_create: false`, and `integration_id: null` for any `fabrica/*` context). When `--include-conventional-commits` is supplied (valid when `merge.strategy` is `squash` or `rebase`), `fabrica init` appends:

```json
{
  "type": "commit_message_pattern",
  "parameters": {
    "name": "Conventional Commits",
    "negate": false,
    "operator": "regex",
    "pattern": "^(feat|fix|refactor|perf|style|test|docs|build|ops|ci|chore|revert)(\\([A-Za-z0-9._/-]+\\))?(!)?: [^\\s]"
  }
}
```

#### Critical ruleset interaction invariants

1. **Multi-App `fabrica/*` Check Runs MUST NOT pin `integration_id`:** Under [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md), each authoring agent App in a pool (`Alejandro`, `Beatriz`, `Carlos`, ...) publishes `fabrica/human-merge-gate`, `fabrica/local-check`, and `fabrica/test-validity` under its own distinct GitHub App `integration_id`. Listing a `fabrica/*` check in `required_status_checks` with a specific `integration_id` will permanently block PRs authored by every other agent in the pool. Any `fabrica/*` entry in `required_status_checks` MUST keep `integration_id` unset (`null` / "Any source"); `fabrica doctor` warns if a pinned `integration_id` is detected on a `fabrica/*` check.
2. **Complementarity between scoped `CODEOWNERS` and `fabrica/human-merge-gate`:** Scoped `CODEOWNERS` enforces *static path-based* reserved gates (`merge.require_human_paths`) cryptographically inside GitHub even if an agent token is misused. Requiring [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md)'s `fabrica/human-merge-gate` (which emits `skipped` on clear PRs and `action_required` → `success` on human-gated PRs) additionally surfaces *dynamic label-based* gates (`require-human-merge`) in GitHub's merge button. Both compose cleanly without conflict.
3. **`commit_message_pattern` MUST target `~DEFAULT_BRANCH` only (never `~ALL`):** Stage 5c syncs feature branches via `git merge origin/<default>`, producing standard Git merge commits (`Merge remote-tracking branch 'origin/main' into ...`). Applying `commit_message_pattern` to `~ALL` branches rejects Stage 5c pushes on feature branches. Similarly, `merge.strategy: merge` generates `Merge pull request #<n> ...` commits on `<default>` that fail a strict Conventional Commit regex; `fabrica init --include-conventional-commits` rejects `merge.strategy: merge` fail-fast, and `fabrica doctor` warns on mismatches.
4. **Configuration contradiction checks:** `fabrica doctor` cross-checks `.fabrica/config.yml` against active default-branch rules and flags contradictions:
   * `merge.strategy: merge` paired with active `required_linear_history`.
   * `merge.strategy` excluded from active `pull_request.allowed_merge_methods`.
   * Active `pull_request.required_approving_review_count` exceeding `review.required_approvals` or below it.
5. **Why Push Ruleset `file_path_restriction` is NOT the primary reserved-path gate:** Push Rulesets (`target: "push"`, `type: "file_path_restriction"`, supported on private/internal repositories and their fork networks on GitHub Team and Enterprise—not on public repositories) reject `git push` to matching paths on *every* branch for non-bypass actors—meaning agents cannot even open a feature-branch PR modifying `.fabrica/config.yml`, `AGENTS.md`, or prompts for human review and Stage 6 approval. Scoped `.github/CODEOWNERS` + `require_code_owner_review: true` allows agents to propose, test, and peer-review reserved-path PRs while blocking merge to `<default>` until a human Code Owner approves. Private/internal Team and Enterprise repositories may still add `file_path_restriction` selectively for paths that agents should never push at all (for example production signing keys); `fabrica doctor` (in Tier 2 deep inspection) warns if a `file_path_restriction` overlaps `merge.require_human_paths` so operators recognize agents will be blocked at Stage 3 push rather than Stage 6 merge.

### 3. `refs/fabrica/locks/*` compatibility and least-privilege agent App boundary

#### Exact Git Data API operations on `refs/fabrica/locks/*`

Fabrica uses custom Git refs outside `refs/heads/*` and `refs/tags/*` for distributed coordination:

| Lock ref                                                 | Governing ADR                                                                                        | Git Data API operations executed by agents                                                                             |
|----------------------------------------------------------|------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------|
| `refs/fabrica/locks/backlog`                             | [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (`fabrica-github/src/backlog_lock.rs`) | `POST /git/commits` (orphan, default-branch tree SHA), `POST /git/refs`, `DELETE /git/refs/...` (release & stale reap) |
| `refs/fabrica/locks/runner/{sanitized_agent}-{hash:08x}` | [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)                     | `POST /git/commits`, `POST /git/refs`, non-force `PATCH /git/refs/...` (heartbeat renewal), `DELETE /git/refs/...`     |
| `refs/fabrica/locks/security_review`                     | [ADR 0015](./0015-periodic-security-review-workflow-topology.md)                                     | `POST /git/commits`, `POST /git/refs`, non-force `PATCH /git/refs/...` (CAS lease renewal), `DELETE /git/refs/...`     |

#### Compatibility with repository-wide and organization-wide Rulesets

GitHub Repository Rulesets support three target namespaces:

* `target: "branch"` evaluates **exclusively `refs/heads/*`** (even `~ALL` expands only to all branches under `refs/heads/*`).
* `target: "tag"` evaluates **exclusively `refs/tags/*`**.
* `target: "push"` evaluates pushed objects and file paths; Fabrica lock commits reuse the existing default-branch `tree_sha` (zero new blobs or modified paths) via the Git Data API.

This yields three concrete architectural facts:

1. **Zero interference from GitHub.com repo or org Rulesets:** Repository-wide and organization-wide branch or tag rulesets—including `~ALL`, `deletion`, `non_fast_forward`, `commit_message_pattern`, and `required_signatures`—do **not** block creating, renewing, or deleting `refs/fabrica/locks/*`.
2. **Rulesets cannot target `refs/fabrica/locks/*` directly:** GitHub's Ruleset API rejects non-`refs/heads/` patterns on `branch` rulesets and non-`refs/tags/` patterns on `tag` rulesets (HTTP `422`), and any rule blocking `creation` or `deletion` on `refs/fabrica/locks/*` would immediately deadlock `BacklogLockClient` and singleton runner leases. Access to `refs/fabrica/locks/*` is already restricted server-side by GitHub to repository actors holding `contents: write` (external contributors, read-only Apps, and forks cannot mutate lock refs).
3. **GitHub Enterprise Server (GHES) pre-receive hooks:** Unlike GitHub.com Rulesets, custom Git pre-receive hooks on self-hosted GHES receive every ref update including `refs/fabrica/locks/*`. GHES operators deploying org-wide pre-receive hooks for Conventional Commits or GPG/SSH commit signatures MUST explicitly exempt `refs/fabrica/locks/*` (validating subject prefix `fabrica:lock` or `fabrica:lease` followed by a space if desired).

#### Least-privilege GitHub App invariant ([ADR 0006](./0006-github-app-agent-identities.md) amendment)

* **Baseline agent App manifests unchanged:** `build_agent_app_manifest` and `build_read_only_app_manifest` (`crates/fabrica-core/src/pool.rs`) MUST NOT request `administration: write` (and do not add `administration: read` to baseline manifests).
* **Prohibition on `administration: write` for agent identities:** Granting `administration: write` to an autonomous agent App would allow a compromised or misbehaving agent to disable or weaken the very Repository Rulesets governing it. `fabrica doctor` and `fabrica pool status` MUST emit a `WARN` if an agent App installation holds `administration: write`.
* **Prohibition on `~DEFAULT_BRANCH` `bypass_actors` for agent identities:** Because `refs/fabrica/locks/*` does not trigger branch rulesets, agent Apps never need ruleset bypass privileges. When Tier 2 deep ruleset inspection returns `bypass_actors` (GitHub returns `bypass_actors` on `GET /repos/{owner}/{repo}/rulesets/{ruleset_id}` only when the caller has write access to the ruleset), `fabrica doctor` MUST emit a `WARN` if any trusted/configured agent App or the generic repository `Write` role (`RepositoryRole` `id: 4`) appears in `bypass_actors` of a `~DEFAULT_BRANCH` ruleset. (Human `RepositoryRole` `Admin` `id: 5` bypass remains an operator choice, though leaving `bypass_actors: []` is recommended.)

### 4. GitHub plan/tier constraints and always-enforced, tier-aware `fabrica doctor` + `./tools/check`

#### GitHub plan and tier capability matrix

| Governance capability                                                                                                                                                         | Public repo (Free / Pro / Team / Ent)     | Private repo (Free)                             | Private repo (Pro — personal) | Private repo (Team — org)         | Private / internal repo (Enterprise GHEC / GHES) |
|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------|-------------------------------------------------|-------------------------------|-----------------------------------|--------------------------------------------------|
| `.github/CODEOWNERS` file + local structural parity (`fabrica doctor` / `./tools/check`) & online `/codeowners/errors` (`contents: read`)                                     | Supported                                 | Supported (audit works; server gate needs Pro+) | Supported                     | Supported                         | Supported                                        |
| Effective branch rules API (`GET /repos/{owner}/{repo}/rules/branches/{branch}`, `contents: read`)                                                                            | Supported                                 | Unavailable (`403` plan restriction)            | Supported                     | Supported                         | Supported                                        |
| Core branch rules (`deletion`, `non_fast_forward`, `pull_request`, `require_code_owner_review`, `required_status_checks`, `required_linear_history`, `allowed_merge_methods`) | Supported                                 | Unavailable                                     | Supported                     | Supported                         | Supported                                        |
| Push rulesets (`file_path_restriction`, `max_file_size`, `file_extension_restriction`, `max_file_path_length`)                                                                | Unavailable (private/internal repos only) | Unavailable                                     | Unavailable                   | Supported (repo + fork network)   | Supported (repo + fork network)                  |
| Organization-level rulesets (`?includes_parents=true`)                                                                                                                        | Team / Enterprise orgs only               | Unavailable                                     | N/A (personal account)        | Supported (up to 75 org rulesets) | Supported (org & enterprise rulesets)            |
| `evaluate` enforcement mode & Rule Insights                                                                                                                                   | Enterprise orgs only                      | Unavailable                                     | Unavailable                   | Unavailable                       | Supported                                        |
| Commit metadata rules (`commit_message_pattern`, `branch_name_pattern`)                                                                                                       | Enterprise orgs only                      | Unavailable                                     | Unavailable                   | Unavailable                       | Supported                                        |
| Team owners in `CODEOWNERS` (`@org/team`)                                                                                                                                     | Org repos only (personal: `@user`)        | Org repos only (personal: `@user`)              | N/A (personal: `@user` only)  | Supported (`@org/team`)           | Supported (`@org/team`)                          |

#### Two-tier Ruleset and effective-`CODEOWNERS` auditing in `fabrica doctor` ([ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) amendment)

Because `fabrica doctor` runs both in **unattended runner startup preflight** (using a least-privilege agent App with `contents: write` and zero `administration` permission) and **interactively by human operators** (using a `gh` admin session), `fabrica doctor` separates local syntactic/structural parity from online effective validation and uses a two-tier ruleset read strategy:

1. **Check `codeowners_parity` (same-revision default-branch effective ownership) and `codeowners_parity_local` (separate local candidate parity):**
   * **Same-revision default-branch provenance (online mode — requires only `contents: read`):** Before reporting effective-ownership `PASS`, `fabrica doctor` MUST execute both structural coverage verification and GitHub owner validation against the **same resolved default-branch commit SHA** (`<default_branch_sha>`):
     1. Resolve `<default_branch_sha>` on GitHub via `GET /repos/{owner}/{repo}/git/ref/heads/{default_branch}` (existing `GhClient::get_git_ref`).
     2. Read `.github/CODEOWNERS` at that exact `<default_branch_sha>`—from the local Git object store when `<default_branch_sha>` is locally present (e.g., `git show <default_branch_sha>:.github/CODEOWNERS` after refreshing `origin/<default_branch>`), or via GitHub's Contents API (`GET /repos/{owner}/{repo}/contents/.github/CODEOWNERS?ref=<default_branch_sha>`, falling back to `GET /repos/{owner}/{repo}/git/blobs/{blob_sha}` for files >1 MB). Run Section 1's structural coverage verifier against `merge.require_human_paths ∪ {.github/CODEOWNERS}` on that `<default_branch_sha>` blob (corroborating against `git ls-tree -r --name-only <default_branch_sha>` when `<default_branch_sha>` is locally present and flagging shadowed `CODEOWNERS` / `docs/CODEOWNERS` at `<default_branch_sha>`).
     3. Call `GET /repos/{owner}/{repo}/codeowners/errors?ref=<default_branch_sha>` pinned to the **exact same `<default_branch_sha>`** so GitHub validates that every listed `@user` and `@org/team` in that exact revision exists, is visible, and holds explicit repository `write` permission (plus file-size <3 MB and GitHub-side syntax checks).
     4. **Never combine differing revisions:** `fabrica doctor` MUST NEVER pair structural coverage of a local checkout (or a stale `origin/<default_branch>` commit) with `/codeowners/errors` from a different `<default_branch>` commit to report effective-ownership `PASS`. For example, when `--config` runs against a local checkout that adds `/.fabrica/ @maintainer` while `<default_branch>` contains only unrelated valid ownership rules, `codeowners_parity` evaluates `<default_branch_sha>:.github/CODEOWNERS`, detects that `.fabrica/**` is uncovered on `<default_branch>`, and reports `FAIL` (exit code `1`).
   * **Separate local candidate parity (`codeowners_parity_local`):** Whenever `fabrica doctor` runs online with `--config` or detects that the local working-tree `.github/CODEOWNERS` differs from `<default_branch_sha>:.github/CODEOWNERS` (including when `.github/CODEOWNERS` is not yet committed on `<default_branch_sha>`), it emits a separate `codeowners_parity_local` check running Section 1's offline structural coverage verifier and `git ls-files` corroboration against the local checkout's `.github/CODEOWNERS`. `codeowners_parity_local` reports advisory candidate status explicitly (`PASS (local candidate syntactic/structural parity only; not effective on <default_branch>@<default_branch_sha>)` or `WARN` on local candidate issues) and never substitutes for default-branch effective-ownership verification in `codeowners_parity`.
   * **Dispositions and unavailable-verification handling (always enforced):**
     * **Offline mode (`fabrica doctor --offline` / Cargo tests):** `codeowners_parity` evaluates the local checkout's `.github/CODEOWNERS` (or `origin/<default>` when loaded without `--config`) using Section 1's structural coverage verifier and `git ls-files` corroboration, reporting syntactic/structural parity explicitly (`PASS (syntactic/structural parity only; online owner-eligibility not verified)`); never claims effective server-side ownership without online validation, and omits `codeowners_parity_local`.
     * **Online mode, same-revision structural parity + zero `/codeowners/errors`:** `codeowners_parity` reports `PASS` (effective ownership verified on `<default_branch>@<default_branch_sha>`) **only** when both structural coverage of `<default_branch_sha>:.github/CODEOWNERS` and `GET /repos/{owner}/{repo}/codeowners/errors?ref=<default_branch_sha>` succeed against the same resolved `<default_branch_sha>`.
     * **Online mode, matching revision provenance or `/codeowners/errors` unavailable:** If `<default_branch_sha>` cannot be resolved, `.github/CODEOWNERS` at `<default_branch_sha>` cannot be retrieved (HTTP `403`, network/API error, or HTTP `404` when `.github/CODEOWNERS` is not yet committed on `<default_branch>`), or `/codeowners/errors?ref=<default_branch_sha>` is unavailable (HTTP `403`, `404`, or network/API error), `codeowners_parity` MUST NOT report effective-ownership `PASS`; it emits `FAIL` (exit code `1`) detailing why same-revision default-branch verification could not be completed (operators explicitly requesting offline-only local structural validation use `fabrica doctor --offline`).
     * **Parity gaps, indeterminate coverage, or `/codeowners/errors` entries on `<default_branch_sha>` (or local checkout under `--offline`):** Always emits `FAIL` (exit code `1`) for missing/malformed `.github/CODEOWNERS`, uncovered reserved paths or ownerless overrides, `IndeterminateCoverage`, missing `.github/CODEOWNERS` self-protection, `[bot]` owners, shadowed duplicate files, or any error returned by `/codeowners/errors`. Catch-all `*` rules emit `WARN` (so human-reviewed repositories are alerted about blocked autonomous `[bot]` convergence without falsely reporting unprotected reserved paths).
2. **Check `rulesets_audit` (online, always enforced, permission- and tier-aware):**
   * **Tier 1 (effective active branch rules — requires only `contents: read`):** Paginate `GET /repos/{owner}/{repo}/rules/branches/{default_branch}?per_page=100` across all pages. GitHub returns the flat list of all **active** rules (including inherited Team/Enterprise organization rulesets) governing `<default>` without needing `administration` permissions.
     * Verify core governance rules (`FAIL`, exit code `1` if missing or contradictory): `deletion`, `non_fast_forward`, `pull_request` with `require_code_owner_review: true`, `dismiss_stale_reviews_on_push: true`, `require_last_push_approval: true`, `required_review_thread_resolution: true`, `required_approving_review_count >= review.required_approvals`, and merge-strategy compatibility (`allowed_merge_methods` matching `merge.strategy`, plus `required_linear_history` when `merge.strategy != merge` and omitted when `merge.strategy == merge`).
     * Check `required_status_checks` for any `fabrica/*` check pinned to a non-null `integration_id` (`WARN`).
     * Check optional `commit_message_pattern` presence (informational/`PASS` when present and compatible with `merge.strategy`; **never** `FAIL` when absent, because commit metadata restrictions require a GitHub Enterprise organization and are unavailable on Free, Pro, and Team public or private repositories).
   * **Tier 2 (deep ruleset inspection — paginated list + per-ID detail retrieval):**
     * Paginate `GET /repos/{owner}/{repo}/rulesets?includes_parents=true&per_page=100` across all pages to collect ruleset summaries (`id`, `name`, `target`, `source_type`, `enforcement`). Because the list endpoint returns **summaries** rather than full `rules`, `conditions`, and `bypass_actors`, fetch full details for each relevant ruleset (`target` in `branch`/`push`) via **`GET /repos/{owner}/{repo}/rulesets/{ruleset_id}?includes_parents=true`**.
     * Inspect returned `enforcement`, `conditions`, and `rules` for rulesets stuck in `enforcement: "evaluate"`, feature-branch `commit_message_pattern` rules targeting `~ALL`, and Push Ruleset `file_path_restriction` overlaps with `merge.require_human_paths`.
     * **Distinguish omitted `bypass_actors` from an empty list:** Both `GET /rulesets` and `GET /rulesets/{ruleset_id}` are readable with repository read access (without `administration` permission), and GitHub omits the `bypass_actors` field unless the caller has **write access to the ruleset** (`administration: write` for repository rulesets, or org ruleset-write access for inherited organization rulesets). `fabrica-github` MUST deserialize `bypass_actors` as `Option<Vec<BypassActor>>` (never defaulting an omitted field to `[]`):
       * When `bypass_actors` is `Some(actors)`: audit `actors` for agent Apps or `RepositoryRole` `Write` (`id: 4`) and treat `Some([])` as verified zero bypass actors.
       * When `bypass_actors` is `None` (expected for least-privilege agent Apps and read-only tokens): do **not** treat bypasses as empty and do **not** emit a failure; record explicitly in `rulesets_audit` detail that `bypass_actors` inspection was unavailable without ruleset write access (operators can run `fabrica doctor` with `administration: write` to audit bypass actors).
     * On HTTP `403`/`404` for list or individual inherited-ruleset detail requests: skip the uninspectable ruleset gracefully without failing Tier 1 effective-rule verification.
   * **Tier/plan and classic Branch Protection handling:**
     * If Tier 1 returns HTTP `403` with GitHub's plan-upgrade message (private repository on GitHub Free): emit `FAIL` (exit code `1`) explaining that mandatory server-enforced Repository Rulesets require GitHub Pro, Team, or Enterprise for private repositories (or public repository visibility).
     * If Tier 1 returns an empty rule list `[]`: emit `FAIL` (exit code `1`) noting that active default-branch Repository Rulesets are required (and if classic Branch Protection is used instead of Rulesets, instructing operators to migrate to Repository Rulesets via `fabrica init --provision-ruleset` or `--print-ruleset` so `fabrica doctor` can verify effective rules with `contents: read`).

#### `./tools/check` integration without duplicating glob parsing

To keep parity verification authoritative across both `timfpark/fabrica` and downstream repositories without maintaining a fragile duplicate `.gitignore` glob parser in Bash:

* The canonical parser and parity evaluator live exclusively in `fabrica-core::governance`.
* `timfpark/fabrica` enforces its own `.fabrica/config.yml` ↔ `.github/CODEOWNERS` parity via a deterministic Cargo workspace test executed automatically by `./tools/check` (`cargo test --locked`), failing CI immediately whenever a PR adds a path to `merge.require_human_paths` without updating `.github/CODEOWNERS`.
* Downstream repositories invoke `fabrica doctor` (or `fabrica doctor --offline` in CI / local pre-push scripts) to run the exact same `fabrica-core::governance` parity check before pushing.

### 5. `fabrica init` scaffolding and opt-in Ruleset provisioning ([ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) amendment)

`fabrica init` (`crates/fabrica-runner/src/cli.rs`, `crates/fabrica-runner/src/init.rs`, `crates/fabrica-core/src/init.rs`) gains focused, opt-in governance flags while keeping default `fabrica init` behavior non-destructive and backward-compatible:

| `fabrica init` flag                                  | Behavior                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
|------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `--codeowners-owner <@user\|@org/team>` (repeatable) | Scaffolds `.github/CODEOWNERS` from resolved `merge.require_human_paths` + `/.github/CODEOWNERS` inside `# fabrica:codeowners:start`/`end` markers. Preserves an existing `.github/CODEOWNERS` (`AlreadyExists`) unless `--sync-codeowners` is also passed. Validates owner token syntax and rejects `[bot]` logins fail-fast.                                                                                                                                                                      |
| `--sync-codeowners`                                  | Requires `--codeowners-owner`. Surgically updates only the `# fabrica:codeowners:start`..`# fabrica:codeowners:end` block inside an existing `.github/CODEOWNERS`, preserving surrounding custom human rules byte-for-byte; fails cleanly without clobbering if markers are absent.                                                                                                                                                                                                                 |
| `--print-ruleset`                                    | Prints the canonical `fabrica-default-branch` Repository Ruleset JSON payload (Section 2) to `stdout` and exits without mutating GitHub or local files (suitable for Terraform, GitOps, or manual `gh api`).                                                                                                                                                                                                                                                                                        |
| `--provision-ruleset`                                | Opt-in operator-only GitHub mutation: paginates `GET /repos/{owner}/{repo}/rulesets?includes_parents=false&per_page=100` to look up a repository-level ruleset with exact name `"fabrica-default-branch"`, then creates via `POST /repos/{owner}/{repo}/rulesets` or updates via `PUT /repos/{owner}/{repo}/rulesets/{ruleset_id}`. Respects `--dry-run` (`WouldCreate` / `WouldUpdate`). Requires human admin credentials (`administration: write`); never auto-enabled by default `fabrica init`. |
| `--include-conventional-commits`                     | Modifier for `--print-ruleset` / `--provision-ruleset`: appends the RE2 Conventional Commits `commit_message_pattern` rule on `~DEFAULT_BRANCH` (rejected if `merge.strategy == merge`).                                                                                                                                                                                                                                                                                                            |
| `--required-check <context>` (repeatable)            | Modifier for `--print-ruleset` / `--provision-ruleset`: adds `required_status_checks` entries (`integration_id: null` for `fabrica/*` contexts).                                                                                                                                                                                                                                                                                                                                                    |
| `--ruleset-enforcement <active\|evaluate>`           | Modifier for `--print-ruleset` / `--provision-ruleset` (default `active`; `evaluate` supports Enterprise dry-run rollout).                                                                                                                                                                                                                                                                                                                                                                          |

Additional `fabrica init` invariants:

* **Never invent placeholder owners:** If `--codeowners-owner` is omitted and `.github/CODEOWNERS` does not exist, `fabrica init` does **not** guess `@<org>` (invalid on organization repos) or write fake `@owner` placeholders; it records an `InitActionStatus::Skipped` item in `InitReport` with the exact command to scaffold `.github/CODEOWNERS`.
* **Graceful tier/permission failure on `--provision-ruleset`:** If `POST /repos/{owner}/{repo}/rulesets` or `PUT /repos/{owner}/{repo}/rulesets/{ruleset_id}` returns HTTP `403` (missing `administration: write` or GitHub Free private repository) or HTTP `422` (for example, `--include-conventional-commits` or `--ruleset-enforcement evaluate` on a non-Enterprise repository), `fabrica init` records a descriptive `Failed` item in `InitReport` with actionable remediation (such as removing `--include-conventional-commits` / `--ruleset-enforcement evaluate` or using `--print-ruleset`) without rolling back already-provisioned labels, Backlog Issue, or starter files.

### 6. Configuration, diagnostics, and crate placement

#### `.fabrica/config.yml` (`version: 1`) reserved-path default (no opt-out governance toggles)

```yaml
merge:
  strategy: squash # squash | merge | rebase
  delete_branch: true
  require_human_paths: # Reserved paths requiring human sign-off (mirrored in .github/CODEOWNERS)
    - .fabrica/**
    - .github/CODEOWNERS
    - .github/workflows/**
```

Configuration and enforcement rules:

* `codeowners_parity` and `rulesets_audit` are **always enforced** with no `advisory` or `off` opt-out modes in `.fabrica/config.yml`.
* `MergeConfig::default()` and `crates/fabrica-core/templates/config.yml` include `.github/CODEOWNERS` in `merge.require_human_paths`. Existing `.fabrica/config.yml` files omitting `.github/CODEOWNERS` remain syntactically valid, and `fabrica doctor` fails (`FAIL`, exit code `1`) until `.github/CODEOWNERS` self-protection is added and covered.

#### `fabrica doctor` check surface

| Check name                | Failure severity (always enforced)                                                                           | Required GitHub permission                                                                                                                                                                           |
|---------------------------|--------------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `codeowners_parity`       | `FAIL` (exit code `1`; catch-all `*` rule emits `WARN`)                                                      | None under `--offline` (syntactic/structural parity only); `contents: read` online (`GET /git/ref/heads/{branch}`, `GET /contents/.github/CODEOWNERS?ref={sha}`, `GET /codeowners/errors?ref={sha}`) |
| `codeowners_parity_local` | `WARN` (advisory candidate check emitted online on local diff / `--config`; use `--offline` to enforce)      | None (local working-tree syntactic/structural parity only)                                                                                                                                           |
| `rulesets_audit`          | `FAIL` (exit code `1` on core rules / plan block; Enterprise-only rules & Tier 2 advisories stay `WARN`)     | `contents: read` (Tier 1 effective rules + Tier 2 `rules`/`conditions`); `administration: write` (ruleset write) to inspect `bypass_actors`                                                          |

#### Rust workspace crate placement ([ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

| Crate            | Kind           | Responsibility for ADR 0021                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
|------------------|----------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`   | Contract       | `.github/CODEOWNERS` default in `MergeConfig::default()` & `templates/config.yml`, pure `governance` module (`CodeownersFile` parser, translator, structural coverage + tracked-file parity verifier, Ruleset JSON builder, rule-audit evaluator)                                                                                                                                                                                                                                  |
| `fabrica-github` | Implementation | `GhClient` `get_repo_file_at_ref` (`GET /contents/{path}?ref={sha}` with Git Blob fallback), `get_codeowners_errors` (`GET /codeowners/errors?ref={sha}`), paginated `get_branch_rules` (`GET /rules/branches/{branch}`), paginated `list_repo_rulesets` (`GET /rulesets`) + `get_repo_ruleset` (`GET /rulesets/{ruleset_id}` with `Option<Vec<BypassActor>>`), typed `403` classification, and admin-only `upsert_repo_ruleset` (`POST /rulesets` / `PUT /rulesets/{ruleset_id}`) |
| `fabrica-runner` | Binary         | `fabrica init` governance flags (`--codeowners-owner`, `--sync-codeowners`, `--print-ruleset`, `--provision-ruleset`), `fabrica doctor --offline` flag, always-enforced `codeowners_parity` (same-`<default_branch_sha>` provenance), `codeowners_parity_local`, & `rulesets_audit` checks, `administration: write` warning on agent Apps, and integration tests                                                                                                                   |
| `tools/check`    | Repo gate      | Runs workspace Cargo tests validating `timfpark/fabrica`'s own `.fabrica/config.yml` and `.github/CODEOWNERS` structural parity via `fabrica-core::governance`                                                                                                                                                                                                                                                                                                                     |

## Alternatives considered

### 1. Client-side Stage 6 `merge.require_human_paths` enforcement only

Leaving reserved-path enforcement strictly inside `fabrica-agent` Stage 6 avoids `.github/CODEOWNERS` maintenance and GitHub plan considerations. We rejected keeping client-side enforcement alone because any misconfigured runner, stale binary, or misused agent installation token can bypass Stage 6 and merge changes to `.fabrica/config.yml`, prompt templates, or `tools/check` with only a peer bot approval. Pairing client-side Stage 6 handoffs with server-enforced scoped `CODEOWNERS` and a `~DEFAULT_BRANCH` Ruleset provides true defense-in-depth.

### 2. Global catch-all `*` `CODEOWNERS` with `GH_TOKEN` machine-user accounts

Listing `* @org/maintainers` in `.github/CODEOWNERS` enforces human ownership across the entire repository, and switching agents from GitHub Apps back to `GH_TOKEN` machine users would allow adding bots to a team. We rejected this because global `CODEOWNERS` either forces human review on every routine PR (eliminating autonomous convergence) or requires adding bot accounts to the owning team (which defeats server-side separation between bot-mergeable and human-only paths). Reserved-path-only `CODEOWNERS` achieves both goals natively with GitHub App pools.

### 3. Push Rulesets (`file_path_restriction`) as the primary reserved-path gate

Using a `target: "push"` Ruleset with `file_path_restriction` blocks writes to reserved paths before a PR is even opened. We rejected it as the primary mechanism for two reasons: (1) GitHub restricts Push Rulesets to private and internal repositories (and their fork networks) on GitHub Team and Enterprise plans, excluding all public repositories as well as Free and Pro private repositories; and (2) blocking pushes prevents agents from proposing well-tested PRs that update `.fabrica/config.yml`, `AGENTS.md`, or prompt templates for human review and approval at Stage 6. Scoped `CODEOWNERS` + `require_code_owner_review: true` works across Free/Pro/Team/Enterprise public repositories and Pro/Team/Enterprise private repositories while preserving agent-authored, human-approved reserved-path PRs.

### 4. Granting `administration: read` or `administration: write` to per-agent GitHub Apps

Granting `administration: write` to `build_agent_app_manifest` would let agent Apps inspect `bypass_actors` on `GET /repos/{owner}/{repo}/rulesets/{ruleset_id}` and auto-provision Rulesets, while `administration: read` is unnecessary because both `GET /repos/{owner}/{repo}/rules/branches/{default_branch}` and `GET /repos/{owner}/{repo}/rulesets/{ruleset_id}` (for `rules`, `conditions`, and `enforcement`) are readable with repository read access (`contents: read`), and GitHub withholds `bypass_actors` unless the caller holds ruleset write access. We rejected `administration: write` unconditionally because an agent must never hold permission to weaken its own branch governance, and we kept baseline agent App manifests free of `administration` scopes so existing pools require zero permission upgrades while human operators with `administration: write` can still run `fabrica doctor` to audit `bypass_actors`.

### 5. Classic Branch Protection API instead of Repository Rulesets

Auditing and provisioning `/repos/{owner}/{repo}/branches/{branch}/protection` covers legacy repositories. We selected Repository Rulesets as the canonical target because Rulesets support `~DEFAULT_BRANCH` targeting, multi-rule composition with inherited organization policies, `allowed_merge_methods`, `commit_message_pattern`, and `contents: read` inspection via `/rules/branches/{branch}` (whereas classic Branch Protection requires `administration: read` even for read-only inspection). Classic Branch Protection repositories fail `rulesets_audit` (exit code `1`) with explicit migration instructions to Repository Rulesets in `fabrica doctor`.

### 6. Duplicating a Bash/awk `CODEOWNERS` glob parser inside `tools/check`

Checking `CODEOWNERS` parity purely in Bash inside `tools/check` would run even under `--skip-rust`. We rejected duplicating `.gitignore`-subset last-match-wins glob semantics in Bash/awk because subtle translation divergences between `globset` and shell regexes would cause false positives or missed un-owning resets, and downstream repositories do not vendor `tools/check`. Keeping the single canonical engine in `fabrica-core::governance` gives both `fabrica doctor` and `./tools/check` (via `cargo test --locked`) identical, thoroughly tested parity semantics.

### 7. Optional `advisory` or `off` governance opt-out modes

Exposing `governance.codeowners_parity` and `governance.rulesets_audit` toggles (`off | advisory | enforce`) would allow repositories—including GitHub Free private repositories—to run with non-fatal warnings or disable server-side governance checks entirely. We rejected opt-out modes because silent fallback to client-side-only Stage 6 enforcement leaves the core security boundary unverified and lets adoption drift indefinitely. Always enforcing `codeowners_parity` and `rulesets_audit` (while keeping Enterprise-only rules such as `commit_message_pattern` optional) guarantees every Fabrica-managed repository enforces server-side reserved-path governance without blocking Free public, Pro, or Team repositories.

## Consequences

### Positive

* **Unbypassable server-side governance for reserved paths:** Even a compromised or misconfigured agent token can no longer merge edits to `.fabrica/**`, `.github/CODEOWNERS`, `.github/instructions/**`, `**/AGENTS.md`, `tools/check`, `crates/fabrica-core/prompts/**`, or `deploy/**` without an `APPROVED` review from a human Code Owner covering the reviewed diff (complemented by Stage 6's retained [ADR 0002](./0002-issue-agent-lifecycle.md) exact-`headRefOid` verification in the runner).
* **Autonomous `[bot]` peer-review velocity preserved:** Because `.github/CODEOWNERS` omits catch-all `*` rules, routine feature and bug-fix PRs continue merging autonomously after peer GitHub App approvals.
* **Mandatory adoption with zero new agent App permissions:** Always-enforced `codeowners_parity` and `rulesets_audit` eliminate silent client-side-only drift without adding config toggles or `administration` scopes to agent Apps, and `refs/fabrica/locks/*` continues operating without Ruleset bypasses.
* **Drift prevention and clean operator onboarding:** `fabrica init` deterministically scaffolds scoped `.github/CODEOWNERS` and `fabrica-default-branch` Ruleset payloads, while `fabrica doctor` and Cargo tests catch `.fabrica/config.yml` ↔ `.github/CODEOWNERS` drift and Ruleset/config contradictions before they break Stage 5/6 convergence.

### Trade-offs and operational considerations

* **Mandatory adoption requires GitHub Pro/Team/Enterprise for private repositories (or public visibility):** Because GitHub restricts Repository Rulesets on private repositories to GitHub Pro, Team, and Enterprise—and Fabrica enforces `rulesets_audit` without `advisory`/`off` opt-out modes—private repositories on GitHub Free will fail `fabrica doctor` and runner startup preflight (exit code `1`) until upgraded or made public. Existing adopting repositories must also commit `.github/CODEOWNERS` (including `/.github/CODEOWNERS`) and provision `fabrica-default-branch` when upgrading to runners implementing this ADR. (`fabrica doctor --offline` remains available for local-only structural `CODEOWNERS` parity checks.)
* **Manual operator step for Ruleset provisioning:** Because agent Apps intentionally lack `administration: write`, enabling the `fabrica-default-branch` Ruleset requires a human repository administrator to run `fabrica init --provision-ruleset` (or apply `--print-ruleset` via Terraform/GitHub UI) once per repository.
* **Personal repositories cannot use `@org/team` owners:** Personal accounts (such as individual-owned repositories) must list individual `@username` handles in `.github/CODEOWNERS`; organization repositories are encouraged to use `@org/<maintainers-team>` so individual PTO does not stall reserved-path merges.
* **GHES pre-receive hook awareness:** Self-hosted GitHub Enterprise Server deployments with custom pre-receive hooks must explicitly exempt `refs/fabrica/locks/*` so lock commits and lease renewals are not rejected.

## Follow-up decisions

Recommended implementation sequence for `needs-triage` follow-up stories:

1. **Scoped `CODEOWNERS` parity engine and `fabrica init`/`doctor` integration (`fabrica-core`, `fabrica-github`, `fabrica-runner`):**
   * Add `.github/CODEOWNERS` to `MergeConfig::default()` and `crates/fabrica-core/templates/config.yml`.
   * Implement `fabrica-core::governance` (`CodeownersFile` parser, `globset`-to-`CODEOWNERS` translator, decidable-subset structural coverage verifier with last-match-wins ownerless-override and `IndeterminateCoverage` handling, tracked-file corroboration, catch-all/`[bot]`/self-protection/duplicate linter, and `# fabrica:codeowners:start`/`end` managed-block writer).
   * Add `get_repo_file_at_ref` (`GET /repos/{owner}/{repo}/contents/{path}?ref={sha}` with Git Blob fallback) and `get_codeowners_errors` (`GET /repos/{owner}/{repo}/codeowners/errors?ref={sha}`) in `fabrica-github`, wire `--codeowners-owner` and `--sync-codeowners` into `fabrica init`, and wire `fabrica doctor --offline`, always-enforced same-`<default_branch_sha>` `codeowners_parity` (failing closed with exit code `1` whenever revision provenance cannot be established), and separate `codeowners_parity_local` candidate reporting into `fabrica doctor`.
2. **Repository Rulesets reader, always-enforced tier-aware `rulesets_audit`, and opt-in provisioning (`fabrica-core`, `fabrica-github`, `fabrica-runner`):**
   * Add `fabrica-default-branch` Ruleset JSON builder and effective-rule / deep-ruleset audit evaluator in `fabrica-core::governance` (including strict `pull_request` rules, `merge.strategy` contradiction checks, multi-App `fabrica/*` `integration_id` checks, `Option<Vec<BypassActor>>` omitted-vs-empty `bypass_actors` checks, and `~ALL` `commit_message_pattern` / `file_path_restriction` hazard checks).
   * Add paginated `get_branch_rules`, paginated `list_repo_rulesets` + per-ID `get_repo_ruleset` (with typed `403` plan vs. permission classification and `Option<Vec<BypassActor>>`), and `upsert_repo_ruleset` (`POST /rulesets` / `PUT /rulesets/{ruleset_id}`) in `fabrica-github`.
   * Wire always-enforced `rulesets_audit` (plus the agent-App `administration: write` warning) into `fabrica doctor` and `--print-ruleset` / `--provision-ruleset` / `--include-conventional-commits` / `--required-check` / `--ruleset-enforcement` into `fabrica init`.
3. **Self-adoption in `timfpark/fabrica`:**
   * Commit scoped `.github/CODEOWNERS` mirroring `.fabrica/config.yml` `merge.require_human_paths` (adding `.github/CODEOWNERS` to `merge.require_human_paths`), add a Cargo workspace parity test executed by `./tools/check`, and enable `fabrica-default-branch` on `timfpark/fabrica`.
4. **Deferred sibling work (already tracked on the Backlog):**
   * `#439`: Settle GitHub App cryptographic commit signing (`required_signatures` / GraphQL `createCommitOnBranch` vs. SSH/GPG, the remaining half of `#228`).
   * `#226`: Settle GitHub Merge Queue, Pull Request Auto-Merge, and server-side branch updates (`update-branch`).
