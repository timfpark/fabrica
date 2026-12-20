---
title: Operations and Multi-Agent Pool Runbook
description: Operational guide for onboarding repositories with fabrica init, sizing and deploying decoupled multi-agent pools, configuring read-only GitHub App context, enforcing container egress controls, and verifying end-to-end Stages 1-7 execution
author: Tim Park
ms.date: 2026-12-19
ms.topic: how-to
keywords:
  - operations
  - runbook
  - multi-agent pool
  - docker compose
  - github app
  - sandboxing
  - bootstrap verification
estimated_reading_time: 8
---

## Overview

This runbook documents how to onboard a repository onto Fabrica, deploy a decoupled multi-agent Issue Agent pool across Stages 1–7 ([ADR 0002](./adrs/0002-issue-agent-lifecycle.md), [ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md), [ADR 0004](./adrs/0004-backlog-schema-parser-and-lock-protocol.md), [ADR 0005](./adrs/0005-outer-runner-runtime-packaging-and-adoption.md), and [ADR 0006](./adrs/0006-github-app-agent-identities.md)), and run end-to-end two-agent verification. For full CLI flags, environment overrides, and exit codes, see the [Fabrica CLI Reference](./cli.md).

## 1. Repository onboarding (`fabrica init`)

Start with [`fabrica onboard`](./cli.md#fabrica-onboard) in the target checkout. Check the displayed operator and default branch before confirming the preview. Review the proposed differences and GitHub actions before the separate apply prompt. Use a human account with Issues, contents and pull request write access and permission to pin issues. The GitHub setup branch excludes local edits and the local index. If interrupted, correct any permission errors and rerun to resume setup. Review and merge the linked PR separately, then rerun `fabrica onboard` to verify merged owner access and active policy.

For a noninteractive preview, run [`fabrica init --dry-run`](./cli.md#fabrica-init) in the matching checkout. Unlike the retired shell bootstrap, `init` also scaffolds local files. Check the configured backlog and local file plan before applying. Without an installed binary, [run the CLI from source](../tools/README.md#repository-provisioning).

```bash
# Preview GitHub and local starter-file actions without making changes
fabrica init --repo <owner>/<repo> --dry-run

# Apply provisioning (preserves any existing labels, Backlog Issue, or local files)
fabrica init --repo <owner>/<repo>
```

Commit the scaffolded `.fabrica/config.yml` and `.github/ISSUE_TEMPLATE/` files on the default branch alongside your repository's `AGENTS.md` and deterministic local check command (`checks.local_command`).

### Pending PR index

New installations include `fabrica:pending`. To upgrade an existing repository, rerun `fabrica onboard` in its checkout. Review the preview and confirm the missing label before applying. Existing labels keep their spelling, color and description. Rerun to verify that the label no longer appears in the creation plan. `onboard` and `init` use the same label definition. Provisioning does not enable server-side branch updates, auto-merge or Merge Queue. The runner still syncs locally and merges directly.

The label only helps locate PRs. [ADR 0023](./adrs/0023-native-merge-and-branch-updates.md) checkpoints live in standalone `fabrica:idempotency` comments from the PR author. A label alone cannot authorize work. If a write or read-back fails, inspect the PR conversation and GitHub's actual operation state before intervening. Never resubmit because a response or label is missing. Trusted intent can restore the index; remove it only after durable retirement or `done`. Check `marker.rejected` for the reason a checkpoint was ignored, without logging comment bodies.

Tier 1 checks indexed PRs in **all states** and inspects authored open PRs even without a Backlog row or `needs-review`. An incomplete scan defers implementation and new claims. Pending issues retain their slots and cannot enter Stage 5. Other eligible work can proceed. The deadline is the original GitHub intent time plus `polling.ci_timeout_seconds`. The existing same-host singleton lock carries the next recovery poll time across restarts, including longer GitHub backoffs. It never establishes ownership.

Recovery runs even under `direct` and `local`. No new setup or opt-in is needed. The author can withdraw its own verified request after a policy change, lost eligibility or timeout. A standalone `fabrica:idempotency` comment with a `withdraw:` key records the attempt **before** the mutation. Only a fresh matching timeline and inactive request confirm removal. A verified merge wins a cancellation race. An unmerged closure routes an unresolved issue to `needs-human` before retirement.

Check `delivery.recovery` in the author's logs against the PR timeline. `update`, `withdrawn` and `ejected` identify continuations, not permission to push or submit again. For an unconfirmed withdrawal, missing evidence, timeout or external cancellation, have a human inspect the live request, actor, head and base. Do not release ownership or change labels while cancellation is uncertain. Never reverse a human cancellation.

`completion` means the author verified the merged PR, target, original head and actual merge commit, then confirmed the issue and Backlog state. No feature checkout or Backlog row is required. Compare `pr.merged` with GitHub's merge time and commit, not a queue group SHA. Repeated observations share an event ID and the original issue trace. With `merge.delete_branch` enabled, an absent branch needs no action. The runner leaves changed heads and branches in use by another PR alone.

Stage 6 requires a unique closing reference. It closes an open issue only after checking for a reopening and verifies `CLOSED` with `COMPLETED` or a legacy null reason. Inspect conflicting dispositions before releasing a `needs-human` hold. On `backlog_unverified`, check the diagnostic on the issue and the remaining prerequisites. Neither Tier 3 table repair nor synthetic telemetry milestones start or suppress Stage 7.

After a confirmed delegated merge, the author records and verifies `followup` before starting a fresh read-only session. The diff uses the original target and PR head, not the current default branch or a queue group. The author restores the issue discussion, reviews, threads, PR conversation and credit history even if the feature branch and Backlog row are gone. Direct merges keep their normal follow-up flow.

If recovery finds `followup` without `done`, **do not rerun discovery**. Check the closed parent and `followup.failed` for possible partial filings. Compare issues by the PR author, including closed issues, against the parent, PR and actual merge SHA in **Follow-up Metadata**. Verify manually if the lookup was incomplete. Interrupted discovery, unavailable evidence and failed sessions produce `completed_followup_skipped`, not a measured zero.

Verify `issue.completed` after the outcome, then `done` in the PR conversation before `fabrica:pending` disappears. After `done` the author only finishes index cleanup. A crash before `done` can repeat the completion event with the same UUID for that repository, PR, merge SHA and event name. Telemetry is best effort, not a receipt. No new provisioning is required.

### Upgrade an existing repository

1. Run `fabrica onboard` with the replacement binary from the original checkout. Confirm the target for reads. Compare the displayed commit, runtime defaults and explicit opt-outs with the intended policy. Decline the apply prompt to stop without applying that step. If nothing needs changing, there is no apply prompt.
2. Check the operator's dependency probe. It verifies read support, not whether all links exist. If access is unknown, restore Issues read access and retry. Only `merged` can fall back to Markdown on an unsupported host; keep the Markdown prerequisites even if native reads work. `table` skips the probe and backfill. Review any setup differences and confirm only the changes you want. If the command stops at a setup PR, review and merge it, then rerun. An open PR is not active policy.
3. Review the [dependency backfill](#verify-backlog-dependencies) before confirming it separately. Recheck scoped CODEOWNERS and [default-branch protection](#activate-default-branch-protection-before-upgrading-runners). Keep stricter inherited rules. Only missing protection can be created with separate administrator consent.
4. Select the same pool and names. Check the installed grants before confirming any missing registrations or installations. [Upgrade existing GitHub App permissions](#upgrade-existing-github-app-permissions) separately. Do not assume `auto` warnings mean Check Runs are being published.
5. On a completed rerun, expect no new setup PR, Ruleset or App registration. Wait for **Launch ready** and review any online doctor warnings. `later` and a pending PR can also exit successfully. After rollout, inspect a real PR for `fabrica/*` checks on the current head and verify that required CI runs while Draft and that the author promotes it. `needs-review` remains the queue label. With `wait_for_ci: false`, expect a Ready PR at creation. Human review requests are best effort; automatic peer suggestions require trusted peers and a local check.

### Verify Backlog dependencies

On a fresh repository the starter table is empty: expect no dependency prompt or writes. On upgrade, check the repository and Backlog number in the preview against `backlog.issue` or the unique open issue matching `backlog.label`. For each `WOULD_CREATE` pair such as `#11 <- #10`, confirm that #10 really blocks #11. Review skipped issue numbers and malformed table lines. Repair Markdown only under the [Backlog lock](./cli.md#fabrica-backlog-lock). Projects v2 has no issue-table migration.

With Issues write access, answer `yes` at the separate [onboarding prompt](./cli.md#fabrica-onboard). In `merged` mode you can instead enter `skip` and continue. Keep the Markdown prerequisites: this operation neither switches sources nor removes existing links. If the plan changes, review a new preview. For `FAILED` or `UNVERIFIED` pairs, inspect the dependent issue's **Blocked by** list, restore read and write access as needed and rerun. Confirmed changes are not rolled back.

After verification, rerun `fabrica onboard` on the unchanged repository. Expect `ALREADY_EXISTS` for the linked pairs, no dependency prompt and zero dependency writes. Check skipped entries separately before relying on `native`, which ignores the table. The standalone `fabrica backlog sync-dependencies` remains available for a dry run.

[Approved splits](#approve-a-proposed-split) create dependency and Sub-issue links at runtime according to the repository settings. Onboarding only backfills dependencies from the table. It does not attach Sub-issues or change explicit opt-outs.

### Upgrade existing GitHub App permissions

New pool manifests already request Checks (Read and write) for writers and Commit statuses (Read-only) for both roles. For an older pool, use the identity preview in `fabrica onboard` to identify the App, repository and missing grant. The App owner and the account that installed the App may differ.

1. **App owner:** For a missing request, open the displayed permissions link or go to the owning account's **Settings > Developer settings > GitHub Apps > Edit > Permissions & events**. Under **Repository permissions**, change only the listed settings and save. Never give the shared context App write access or add Administration permissions. If request details are unknown, check the settings first. If the App already requests the grant, skip this step.
2. **Installation administrator:** Open the target account's installation link or find the App under **Settings > Applications > Installed GitHub Apps > Configure**. Review the permission update. Approve only if the changes match the preview. Leave repository selection unchanged. If approval is pending or declined, coordinate with the authorized account owner. Do not reinstall, rotate keys or create a replacement App. For a suspended installation, have the administrator restore it first. If the probe was inconclusive, check connectivity and App access before making changes.
3. **Operator:** Rerun `fabrica onboard` with the same selection. Confirm `checks: write granted` on each enabled writer and `statuses: read granted` on both roles when polling is enabled. The registration alone is not proof. Onboarding rereads installation permissions and runs online doctor for each selected agent with the shared context App. A current rerun makes no App changes.

If you decline an optional upgrade, `auto` can launch without publishing Check Runs. Missing status access can leave only Check Runs available for CI, and policies requiring complete evidence can still wait. `enforce` withholds all launch blocks until every writer has Checks write access. Disabled features do not require permission upgrades.

### Approve a proposed split

`decomposition.mode` defaults to `off`. Both `fabrica init` and `fabrica onboard` provision `needs-decomposition` without enabling decomposition, overriding an opt-out or changing existing labels. In `manual` or `auto`, a human with write access can apply the label to an eligible Backlog issue to request a proposal without Stage 2. In `auto`, a Stage 2 `too_complex` verdict also requests a proposal.

**Rollout for `timfpark/fabrica`:** After human review and merge of the protected [configuration](../.fabrica/config.yml) opting into `auto`, rerun `fabrica onboard` with the updated binary in the original checkout. Review the full preview, including `create label: needs-decomposition` (`#7057ff`, `Request agent-assisted issue decomposition`). Decline to make no changes, or confirm the repository setup to create the missing label. Verify it in GitHub under **Issues > Labels**, then rerun `fabrica onboard` and expect `preserve label: needs-decomposition`, not another creation request. No manual label creation is needed.

Verify the rollout from the repository root without splitting live work:

```bash
cargo test --locked -p fabrica-core loads_repo_config_yml_cleanly
cargo test --locked -p fabrica-agent --lib -- \
  decomposition_triggers_handoff_a_single_injected_proposal \
  split_commands_require_a_live_human_and_a_prior_trusted_proposal \
  split_materializes_in_dependency_order_and_replaces_parent_atomically
```

The first test loads the tracked configuration without CLI or environment overrides. The runner tests simulate both triggers and check for one proposal on the `needs-clarification` parent, with no child creation, dependency changes or Backlog split before approval.

Review the child scopes, downstream rewrites and any new prerequisites for a retained parent. Only a human collaborator with write access commenting `/fabrica approve-split <proposal_id>` on the parent can authorize the split. Append overrides such as `d1=opt_b` to change recommended choices, or use `/fabrica decline-split <proposal_id>` to reject the proposal.

Keep the proposing runner identity active. It resumes partial child creation by checking its own issue authorship, idempotency key and parent lineage. If it reports `idempotency_marker_untrusted`, inspect the issue named in the warning; the runner ignores that match. Verify `decomposition.materialized`, the parent's completion comment and the rewritten Backlog rows.

Native links use the existing Issues permissions. After approval, check the following in GitHub:

* **Sub-issues:** With `decomposition.native_sub_issues: true` (default), the parent lists each child. Unsupported hosts report `backlog.capability_unavailable` and retain `fabrica:lineage` in child bodies. Setting `false` disables attachment, not the depth check: the greater of trusted lineage depth and native ancestry counts against `max_depth`.
* **Blocked by:** `backlog.dependency_source: merged` (default) and `native` mirror the approved dependencies. Downstream issues receive replacement blockers first, then retain the parent as a blocker only where `keep_parent: true`. A replaced parent closes as `not_planned`. A rescoped parent stays open and gains only the blockers listed in `parent_depends_on_local`. `table` and the unsupported-host `merged` fallback skip native dependency writes.
* **Issue type:** When `backlog.issue_types.enabled: true` and `inherit_on_decompose: true`, new children inherit the parent's type if present. Retries leave existing children unchanged.

### Activate default-branch protection before upgrading runners

**Before starting or upgrading the pool**, review and merge scoped `.github/CODEOWNERS` changes in the setup PR. Cover `merge.require_human_paths` and the ownership file itself without a catch-all. If no protection or conflicting Ruleset exists, have a human repository administrator review the `fabrica onboard` JSON, including CI names, and confirm creation separately.

**For existing protection**, do not use `init --provision-ruleset` as an upgrade. It replaces the whole Ruleset. Instead:

1. Rerun `fabrica onboard` after merge. Compare the effective gaps with the merged configuration and `# Fabrica required CI contexts:` note. In **Settings > Rules > Rulesets**, match the displayed name, ID, source and scope before editing. If these have changed, stop and rerun.
2. For an **Administrator change plan**, edit the named repository Ruleset in place. Add only missing controls. For example, if the merged minimum is two approvals and an organization rule requires three, keep three. If only `unit tests` is absent, verify its producer and append that check. Keep existing checks, source restrictions, bypass settings and unrelated rules. Do not enable merge queue or auto-merge.
3. Ask the organization or enterprise administrator to inspect inherited restrictions and the repository administrator to inspect custom rules. Resolve duplicate names, unclear scope or missing read access before editing. `evaluate` and `disabled` do not enforce policy. Review their existing controls before activation. If a merge method conflicts, review a compatible `merge.strategy` in a PR rather than relaxing protection. Escalate pinned `fabrica/*` checks to the policy owner: multiple agent Apps require “Any source”.
4. Rerun `fabrica onboard` from the same checkout and confirm the target. It reads effective rules again and validates scoped ownership and GitHub owner access at the displayed default-branch commit. Expect `Governance verified` without another Ruleset write before selecting [repository identities](#per-agent-repository-identity). A remaining mismatch blocks launch.

For the noninteractive `init` path instead, have a human repository administrator review the recipe and apply it using their own GitHub credentials:

```bash
fabrica init --print-ruleset
fabrica init --repo <owner>/<repo> --provision-ruleset --dry-run
fabrica init --repo <owner>/<repo> --provision-ruleset
fabrica doctor --log-format pretty
```

Alternatively, deploy the printed JSON through your existing GitOps process. Provisioning replaces the entire repository-level `fabrica-default-branch` Ruleset, including the bypass list. Include each desired `--required-check <context>` on **every** invocation. Keep `fabrica/*` checks on “Any source” so different agent Apps can satisfy them. Review and retire obsolete policies separately; init does not delete differently named Rulesets.

Confirm `rulesets_audit` verifies active protections before rollout. Classic Branch Protection or `--ruleset-enforcement evaluate` alone does not suffice. `doctor` and runner startup exit `1` if the active rules do not protect against deletion and force pushes, enforce PR and Code Owner review, or match the configured approvals, merge method and linear history requirements. `doctor --offline` cannot confirm server enforcement.

* **HTTP `403`:** Use a human account with `administration: write` to provision. Private repositories need GitHub Pro, Team, or Enterprise. Never give agents this permission or add them to `bypass_actors`. Investigate `WARN` in `fabrica pool status` or `fabrica doctor` and remove excess grants. Agent access can verify active rules even when GitHub hides bypasses; use an operator with ruleset write access to inspect those.
* **HTTP `422`:** Check the JSON and plan. Omit `--include-conventional-commits` and use `active` instead of `evaluate` outside Enterprise. A failed Ruleset step appears in the init report without undoing labels, the Backlog Issue or starter files. Correct the cause and rerun.

### Verify delivery capabilities

No new provisioning is required for fresh or existing installations. Keep `merge.mode: direct` and `merge.update_branch: local`. Run `fabrica doctor --refresh-remote --log-format pretty` with each writer identity and verify `merge_policy`, `rulesets_audit` and `delivery_capabilities` on the reported default branch. Repeat after changing rules or permissions. Offline checks cannot verify delivery.

The configured strategy must be enabled in repository settings and allowed by every applicable PR rule. Use a machine user with repository write access and a token authorized for contents and pull requests, or the existing agent App installation (`contents`, `pull_requests`, `issues` and `actions` write). Fabrica rechecks the installation even if the token has not expired. Only operators change rules. Do not grant agents administration, add bypass actors or enable a queue to resolve a diagnostic.

The [ADR 0023](./adrs/0023-native-merge-and-branch-updates.md) opt-ins remain disabled in this runner. Compatibility checks require protected, enabled Auto-Merge without a queue, or an effective queue matching the configured strategy with `ALLGREEN`. `server_first` requires separate update support and permission; it never waives a local verification requirement.

Queue diagnostics select the latest run for the target branch among the last 100 completed `merge_group` Actions runs. The group and current target tip must share a Git ancestor and identical `.github/workflows` trees. This lets a completed group establish coverage after the target advances, but a workflow change requires fresh group evidence. Fabrica checks required names and App pins on that single group SHA using Check Runs and Commit Statuses (read access). Skipped jobs, PR-only `fabrica/*` checks, unverified required workflows or missing group evidence cannot establish coverage. Dispatch rechecks coverage without treating changes to optional jobs or result order as policy changes.

### Verify external CI before review

Upgrade authors and peers together. No new GitHub integration or provisioning is required. Older runners accepted empty results. With the default review gate, an existing repository now expects external CI even without a [named policy](./cli.md#external-ci-before-review). Do not infer a no-CI policy from an empty PR, a workflow filename or elapsed time.

1. Check the default branch's `.fabrica/config.yml` (or the pinned `--config`), onboarding note and effective required checks. Compare the intended names and sources against a representative completed PR using the runner identity:

   ```bash
   gh api repos/OWNER/REPO/pulls/NUMBER --jq .head.sha
   gh api --paginate 'repos/OWNER/REPO/commits/SHA/check-runs?per_page=100' --jq '.check_runs[] | [.name,.status,.conclusion]'
   gh api --paginate 'repos/OWNER/REPO/commits/SHA/status?per_page=100' --jq '.statuses[] | [.context,.state]'
   ```

2. Replace `SHA` with that exact head. Declare expected contexts explicitly for jobs that can report late. If CI is intentionally absent, confirm `none` with the repository owner. Review changes on the default branch, then run `fabrica doctor --refresh-remote`. On a test PR, verify that a pending or partial head stays queued and that the same head becomes eligible after its last expected result.
3. Inspect the latest attempt per kind and name. Runs pass with `success`, `neutral` or `skipped`; statuses require `success`. Pending checks wait. Failures return to foreground CI handling. Empty, runner-only and disappearing required results are missing. Malformed results, truncated pages and read errors are not proof of absence. `ci.statuses_permission_missing` warns about the compatibility fallback to Check Runs alone. Explicit policies and recorded external requirements need complete reads: grant `statuses: read` or disable status polling only if no status is required.

`ci.review_wait` records the author's first wait for a queued head. The author checks live mergeability even when CI is missing or pending. Only a known conflict or required base update triggers foreground Stage 5c before review, not a missing job or a clean base advance. Unavailable or contradictory evidence still waits for valid results. Normal discovery polls allow scheduling until `polling.ci_timeout_seconds` (default 1,800 seconds from first observation in this runner). A push starts a new wait. At timeout the author rechecks the head before `ci_timeout` escalation. Missing checks alone spend no CI-fix attempts.

After a timeout, check Actions triggers, path filters, permissions and the configured names on that SHA. Restore or rerun CI, restore `needs-review` on the PR to requeue it, then [release the PR hold](#releasing-a-paired-hold). Requeueing after escalation or lifting a `needs-clarification` hold observed on the PR starts a fresh wait even on the same SHA.

### Verify merge queue CI before enforcement

Adding the [CI trigger](../.github/workflows/ci.yml) does not enable a queue. Before requiring one on the default branch, test the [ADR 0023 rollout](./adrs/0023-native-merge-and-branch-updates.md#7-ci-and-rollout) on a protected test branch:

1. Include the test branch in the PR and push filters. Add `merge_group` with `types: [checks_requested]` to **every** required Actions workflow. Keep required job names and dependencies. A group has no `pull_request` object: avoid PR-only guards, check out `github.event.merge_group.head_sha` in every job and key concurrency by group SHA. Cancel superseded PR runs only. Download artifacts from the same run, not from a member PR.
2. Configure external CI to build `gh-readonly-queue/` refs and report checks or statuses on the combined SHA. Never copy green PR results. Do not require PR-only `fabrica/*` contexts unless an independent producer verifies every member and reports on the group.
3. Queue two independently green PRs that fail together, for example one adding a Markdown link and one deleting its target. Record the group head SHA from the event. Use `gh run list --event merge_group --commit <sha>` and inspect each run's checkout logs. Compare the check names, producers and conclusions from `GET /repos/{owner}/{repo}/commits/{sha}/check-runs` and `GET /repos/{owner}/{repo}/commits/{sha}/status` with the test branch's required contexts. Follow all pages.
4. Confirm the combined run fails and the queue rejects the broken combination despite both PRs passing. Fix the incompatibility and verify all required checks run again on the new group SHA. Leave the default branch queue disabled if any required result is missing, skipped or attributed to another SHA.

The [queue ejection diagnostic](../crates/fabrica-agent/src/runner/delivery/ejection.rs) is a read-only library capability. It adds no polling, retries, writes or provisioning. Fresh installs and upgrades keep [direct delivery](./cli.md#merge-delivery-commit-strategy-and-branch-updates). Rerunning `fabrica onboard` does not enable a queue. Verify without GitHub writes using `cargo test --locked -p fabrica-agent -p fabrica-github --lib '::ejection::'`.

For a removal, match the PR timeline's admission and removal IDs, queue, enqueuer and intent window to the observed entry. Stop on a human dequeue. Confirm conflict or explicit update hints against live mergeability. For CI, compare the removal commit with the entry head and inspect its ordered parents. Only the pinned base followed by the submitted PR head isolates a single PR. A missing entry, different group, extra parent or unverifiable history leaves attribution unknown.

Follow the group check's Actions link and verify the `merge_group` SHA, check suite and `run_attempt`. Inspect `GET /repos/{owner}/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs`, matching each failed job's `check_run_url` to the check ID. Compare the same producer, workflow and job on the pinned base push. A matching red base indicates an inherited failure, not a PR regression. Infrastructure signals use the full redacted job log before `prompts.budgets.ci_logs_bytes` limits model-facing tails. If a run expired, changed attempts or conflicts with other evidence, use the removal ID and available links for human investigation.

## 2. Pool sizing and CONWIP tuning

Because GitHub forbids pull request self-approval, autonomous peer code review (Stage 4) requires distinct `GH_TOKEN` actor identities:

* **Minimum pool size:** `review.required_approvals + 1` distinct GitHub actor identities (at least **2** agents when `review.required_approvals: 1`, or **3** when `review.required_approvals: 2`).
* **Recommended starter pool:** **3–5** distinct agent identities provisioned via `fabrica pool provision --count 3` (for example `alejandro`, `beatriz`, `carlos`, `daniela`, `eduardo` per [ADR 0006](./adrs/0006-github-app-agent-identities.md)) paired with `limits.max_active_backlog_items: 3` in `.fabrica/config.yml`.
* **Why CONWIP matters:** Capping active backlog items at `3` keeps agents waiting on CI or peer reviews free to service Stage 1 Tier 2 peer reviews without causing merge-conflict storms, CI queue congestion, or GitHub API rate-limit pressure.

To compare human priority with subsystem preference, follow the
[controlled scheduling trial](./scheduling-trial.md). Upgrade the whole pool with
`backlog.conflict_policy: off` before measuring. Do not tune CONWIP during the comparison.

### Observe authored PRs during foreground work

Roll out [background reconciliation](./adrs/0026-concurrent-agent-execution-and-deterministic-reconciliation.md)
in four steps. No additional daemon, database, webhook, permission or credential is needed.

The [timfpark/fabrica configuration](../.fabrica/config.yml) requires all seven
[CI jobs](../.github/workflows/ci.yml) for promotion and foreground review. Keep
`reconciliation.ci` in sync when adding, removing or renaming jobs. Switching only
`mode` to `observe` or `off` stops background promotion without relaxing the CI check.

#### 1. Establish an off baseline

For a fresh installation, [onboard the repository](#1-repository-onboarding-fabrica-init).
For an upgrade, stop older binaries and upgrade **all** authors and peers. Reconciliation
needs no provisioning. If rerunning [`fabrica onboard`](#upgrade-an-existing-repository),
review the preview, confirm unrelated setup changes separately and verify a completed
rerun creates no setup PR, labels, Ruleset or Apps. It does not enable reconciliation.
Keep existing opt-outs. Omit `reconciliation.mode` or set it to `off`: verify no
`reconciliation.attempt` events or extra polling, and normal foreground Tier 1c progress.
Record review counts, GitHub usage and promotion and pickup times before comparing modes.

Use one runner per repository and author. **Do not allow the same identity to write
from different hosts** without verified cross-host protection (#446, #447). A host-local
lock, heartbeat or separate checkout cannot fence another host. Check
`locks.runner_lease_enabled: true` on every host and [verify acquisition, renewal and
release](#5-multi-agent-container-deployment-and-egress-sandboxing). On an isolated test
repository a live renewing holder must exclude a second host (exit `78`); loss must stop
the writer (exit `1`). If disabled, unverified or mixed with older binaries, restrict
that identity to one host with a shared lock directory or keep it stopped. Even `observe`
and `off` allow foreground writes.

#### 2. Observe without background writes

Edit the existing section in the trusted default branch's `.fabrica/config.yml`, retaining
the [verified external CI policy](#verify-external-ci-before-review) across modes:

```yaml
reconciliation:
  mode: observe
```

Continuous runners load the mode at the normal Stage 1 boundary. During foreground work or an idle wait,
the worker checks the trusted config digest before each sweep. An unreadable file defers observation;
a change stops it until the next trusted reload. An explicit `--config` stays pinned until restart.
Set `mode: off` to roll back. `--once` remains foreground only.

The worker starts with jitter, then polls no faster than `polling.ci_poll_interval_seconds`
(minimum 30 seconds). It rotates through at most one page of 100 pending PR numbers,
checks up to two per 25-second sweep and budgets 1,200 calls per rolling hour.
It skips the foreground PR and linked issues, drops changed snapshots and defers incomplete reads.
Failures back off independently of stage retries. Low or unknown quota, throttling or a token
awaiting foreground renewal can suspend reads. No task crosses a selection or update boundary.
Heartbeat and review renewal keep their own deadlines.

Check the runner's NDJSON for `reconciliation.attempt` and `reconciliation.result`.
Compare `scope: pr` results by repo, PR, issue trace and head against the next foreground decision.
`action: would_promote` predicts discovery only, not approval or complete merge evidence.
Use `scope: sweep` for total `requests` (including conditional requests), `duration_ms` and
`rate_delay_ms`; do not add the per-PR counts again. Only foreground work can claim, publish
code, start an AI session, repair conflicts, convert Ready to Draft or merge.

#### 3. Canary one author

First explain every disagreement with the live foreground decision, including any
intervening push or hold. Leave the shared mode at `observe`. Stop one author, copy
the **complete reviewed config** to an operator-controlled path outside worktrees,
and change only its mode. Do not pin an old snapshot or a PR's policy. For example,
with `Build` as the only expected context:

```yaml
reconciliation:
  mode: enabled
  ci:
    - { kind: check_run, name: Build }
```

Omitting `ci` fails validation in `enabled` mode. Use `ci: none` only for an intentionally
CI-free repository; unexpected checks then prevent promotion and automatic merge remains gated.
Leave `review.draft_pr_lifecycle` and `review.wait_for_ci` on to promote. Do not override
an intentional opt-out. Run `fabrica doctor --config /path/to/canary.yml` and, if healthy,
restart only that author with `fabrica run --config /path/to/canary.yml` and its usual
identity and launch settings. The file is pinned until restart: stop the canary on
trusted policy changes, recompare the whole file and repeat preflight.

Test with a runner-created Draft while the same author works on another issue. Verify the
author's queue label, trace, unique closing issue and current ownership (sole assignee or bot
Backlog owner). A human re-draft, a removed `needs-review`, a `needs-human` or `needs-clarification`
hold on either entity, conflicting or unknown mergeability, or incomplete history stops promotion.
The author checks live GitHub state, policy and exact-head CI on both sides of the Ready mutation.
Ready does not grant approval: peers independently reload the head and CI, and Stage 6 retains
all human and merge gates.

#### 4. Decide whether to expand

Run the [synthetic rehearsal](#automated-full-stages-17-verification-suite) first.
For each cohort, compare a representative busy period with the off baseline. Group by
`repo`, `pr_number` and `head_sha` across runners, not by session or PR number alone.

* **CI to Ready:** use the latest decisive external completion and GitHub's Ready timeline
  event. For verified background transitions `pr.draft_state_changed` has `background: true`,
  `ci_completed_at`, `ready_at` and `ci_to_ready_ms`. Report p50, p95, misses over 60 seconds
  and still-Draft eligible heads overdue, not just successes. Separate missing timestamps,
  no-CI, holds, offline time and throttling; never substitute zero.
* **Ready to claim:** subtract that Ready time from the first subsequent peer `work.claimed`
  timestamp (`tier: 2`, `target_type: pr`) on the same head. Keep unclaimed heads separate.
  `queue_wait_ms` can start at CI completion or PR creation, **not** Ready. Count
  `review.submitted` per head; a conflict known before re-review should not add a review,
  but a late conflict requires fresh CI and verification.
* **Safety and load:** count PR results by `action` and `reason`, including `skip`, `stale_pr`,
  `policy_changed`, `budget`, `timeout` and `rate_limit`. Compare sweep request totals with
  GitHub quota and foreground traffic. Check attempt spacing: transient errors back off
  from one interval to five minutes plus jitter, or longer for server cooldowns. Check
  `runner.heartbeat`, review-claim renewals and runner lease renewals during long stages.

**Go** only with no unsafe or duplicate writes, extra sessions, missed renewals or unexplained
disagreements, no quota pressure (at most 36 calls per sweep and 1,200 per rolling hour
per runner), and no normal-case misses. Normal means a live author, stable eligible head
and policy, 30-second cadence, at most two due PRs, sufficient quota and one-page reads
within 25 seconds. Otherwise stop expansion. With operator approval, add authors in small
cohorts using the same canary procedure. Only after all cohorts pass, review a shared
`enabled` change and retire temporary pins on restart. Preserve deliberate exclusions.

#### Roll back without losing pending work

On any no-go signal, stop pinned canaries and restart on the reviewed `observe` or `off`
policy. For shared configuration, change only the mode and verify reload at the next
cycle; use `off` for quota pressure. For immediate shutdown send `SIGTERM`, allow drain
and check lease release before replacement. Do not kill an in-flight writer to retry it.
For `worker_failed`, `promotion_uncertain` or `promotion_race`, inspect the timeline,
head, CI, ownership and holds before resuming. Never blindly repeat or reverse Ready.
Keep queue labels, claims, attempts and accepted deliveries intact. Verify Tier 1c
rediscovers pending drafts and foreground work continues; confirm no more background
transitions and, in `off`, no sweep traffic. Drain accepted deliveries before downgrading.
On unsupported plans, check `pr.draft_unsupported`; new PRs fall back to Ready.

## 3. Decoupled identity and cross-model diversity

Fabrica enforces a hard credential boundary between the outer runner and Copilot CLI child processes ([ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md) and [ADR 0006](./adrs/0006-github-app-agent-identities.md)):

### Decoupled Copilot CLI authentication

Fabrica never reads or modifies your personal `~/.copilot` directory so unattended agent runs stay isolated from your interactive sessions, trusted folders, and sandbox auth preferences.

* **Interactive host setup (one-time per dedicated `COPILOT_HOME`):** Create an isolated `COPILOT_HOME`, disable sandbox token forwarding in `$COPILOT_HOME/settings.json` (required when `copilot.sandbox: true`, the default in [.fabrica/config.yml](../.fabrica/config.yml)), and authenticate with `/login`:

  ```bash
  export COPILOT_HOME="$HOME/.copilot-fabrica"
  mkdir -p "$COPILOT_HOME" && chmod 700 "$COPILOT_HOME"
  cat > "$COPILOT_HOME/settings.json" <<'EOF'
  {
    "sandbox": {
      "auth": {
        "gh": false,
        "git": false
      }
    }
  }
  EOF
  chmod 600 "$COPILOT_HOME/settings.json"
  env -u COPILOT_GITHUB_TOKEN -u GH_TOKEN -u GITHUB_TOKEN copilot
  ```

  Inside the Copilot session, run `/login` to authenticate the GitHub account holding Copilot access, then exit (`/exit`). Keep `export COPILOT_HOME="$HOME/.copilot-fabrica"` set whenever you run `fabrica doctor` or `fabrica run`.
* **Headless / container alternative:** Skip `COPILOT_HOME` and export a fine-grained PAT with **Copilot Requests** permission (distinct from every agent's `GH_TOKEN`):

  ```bash
  export COPILOT_GITHUB_TOKEN="<copilot-requests-token>"
  ```

  In token mode without `COPILOT_HOME`, Fabrica automatically provisions an ephemeral per-stage `COPILOT_HOME` with sandbox auth forwarding disabled.

### Per-agent repository identity

After governance verification, `fabrica onboard` lists both default pools. For a new pool, enter `Alejandro,Beatriz,Carlos` and confirm the registrations, including the shared read-only App. To reuse a subset, choose the existing pool and enter just those names, such as `Alejandro,Carlos,Fernanda`. Review target access before confirming any browser steps. Add only the target without removing other repositories. If interrupted, finish pending installations and rerun with the same pool and names to reuse saved registrations. If a key is lost, recover the existing App's key and pool record first.

New writer Apps request `metadata: read`, `contents: write`, `issues: write`, `pull_requests: write`, `actions: write`, `checks: write` for publishing Check Runs and `statuses: read` for polling Commit Statuses. Only `checks: write` becomes mandatory when you switch from `auto` to `enforce`. A machine-user `GH_TOKEN` cannot publish Check Runs.

With [isolated Copilot authentication](#decoupled-copilot-cli-authentication) configured, onboarding rechecks the merged configuration, owner eligibility, effective protection and pinned Backlog table, then runs online doctor for each selected identity. If any required check fails, no launch blocks are printed. For a Backlog schema error, repair the [table](./adrs/0004-backlog-schema-parser-and-lock-protocol.md) under the [Backlog lock](./cli.md#fabrica-backlog-lock). Correct the named App's access, local tools or Copilot settings as reported. Have an administrator reconcile any policy drift. Rerun `fabrica onboard` from the original checkout, not from a shared agent checkout.

#### Enable Check Runs without stopping the pool

1. Keep `checks.github_check_runs.mode: auto` while upgrading older Apps one at a time. Run [`fabrica pool status`](./cli.md#fabrica-pool) against each target repository. Do not require `fabrica/*` checks in branch protection yet.
2. For each missing request, have the App owner open `https://github.com/settings/apps/<app-slug>/permissions`. Select **Checks: Read and write** for writers only and **Commit statuses: Read-only** for both roles if polling is enabled. Have the installation administrator [review and accept the update](#upgrade-existing-github-app-permissions) on the target installation. Keep the existing Apps, keys and repository selection.
3. Test the proposed `enforce` configuration with `fabrica pool status --config <path> --json` and `fabrica doctor --config <path>` online under each writer identity. Confirm `checks_write: true` for every writer in the pool report. Restart runners one at a time in `auto` to pick up the grants and verify `fabrica/*` Check Runs on new PR heads. Only then roll out `enforce`.

### Launch and queue the first issue

Wait for **Launch ready**. In separate clean terminals on the same host, run one printed block per selected identity. Install `fabrica` on `PATH` and configure Git for HTTPS clone access to private repositories first. Each block creates a new, unique directory under `$HOME`, even on repeat execution. Never point two agents at one checkout. The blocks carry the verified App IDs, absolute key paths and selected peers only. They export the dedicated `COPILOT_HOME` or require a separately supplied `COPILOT_GITHUB_TOKEN`. Do not reload the full pool environment over the selection.

Onboarding does not start agents or enqueue issues. Open a work item, review its acceptance criteria and remove `needs-triage` when ready. Follow the [Backlog lock protocol](./cli.md#fabrica-backlog-lock) to insert a row in priority order in the linked pinned Backlog. For example, for unblocked issue 42 add `| 42 | #42 Update CLI help | cli | | Ready for implementation | None |`. Leave `Owner` blank and list real prerequisite issue references instead of `None` when applicable.

### Manual Backlog edits

Use [`fabrica backlog lock`](./cli.md#fabrica-backlog-lock) for **every** manual or scripted Backlog Issue edit. The native CLI uses the existing runner lease; no onboarding changes are needed. From source use `./tools/cli backlog lock` and build before acquiring. Verify the target and authorized `gh` profile with `status` and a dry run first:

```bash
fabrica backlog lock status --repo example/demo --gh-user operator
fabrica backlog lock acquire --repo example/demo --gh-user operator --purpose groom --issue 42 --dry-run
```

1. Remove `--dry-run` to acquire. Keep the returned SHA. Use the same repository and identity for every step, including issue reads and writes. `--gh-user` does not switch your shell's active `gh` user.
2. Re-read the pinned Backlog Issue under the lease. Recheck owners and prerequisites and patch only the intended cells on that fresh body.
3. Run `fabrica backlog lock verify -R example/demo -u operator --sha "$lock_sha"` with the SHA from step 1 immediately before saving. On failure, **abort**. Never reuse an old body after reacquiring.
4. Re-read the issue after the write and verify the intended changes and surrounding rows. Reconcile concurrent edits against fresh state, never by blindly replaying the save.
5. Even on error, run `fabrica backlog lock release -R example/demo -u operator --sha "$lock_sha"` for your own acquisition only.

For automation, `fabrica backlog lock exec -R example/demo -u operator --purpose groom -- ./reviewed-edit-script` handles acquisition and cleanup. The script must perform steps 2–4, using `fabrica backlog lock verify --repo "$GH_REPO" --sha "$FABRICA_BACKLOG_LOCK_SHA"` immediately before each write. Only run trusted scripts: the child receives the selected identity.

### Workflow locks and watermarks

The [ADR 0015](./adrs/0015-periodic-security-review-workflow-topology.md) adapters reuse the existing Git contents write grant. New and upgraded installations need no onboarding changes or pre-created refs. Security review defaults to disabled and the runner does not schedule it yet.

`refs/fabrica/locks/security_review` uses a separate 900-second default lease, independent of the Backlog and runner locks. `refs/fabrica/watermarks/security_review` stores only cursor metadata, not findings. Verify renewal, lease loss and cursor conflicts without writing to GitHub using `cargo test --locked -p fabrica-github backlog_lock::tests::workflow`.

### Manual identity setup

* **Automated centralized GitHub App pool (recommended):** `fabrica pool provision` creates one reusable shared pool in `~/.config/fabrica/pools/shared/` (App prefix `<owner>-agent`) with Spanish alternating male/female A–Z write agent Apps plus one shared strictly read-only context App, stores mode-`0400` private keys outside Git, and auto-refreshes 1-hour repo-scoped installation tokens (`<slug>[bot]`). Open each printed URL in a browser signed into the GitHub account with **admin access to your target repository**:

  ```bash
  fabrica pool provision --count 4 --dry-run
  fabrica pool provision --count 4
  fabrica pool status
  eval "$(fabrica pool env --name alejandro)"
  ```

  To reuse the same centralized pool on another repository later (adding the new repository to each existing App's installation), run `fabrica pool provision --repo <owner>/<other-repo> --count 4`. Use `--per-repo` for strict per-repository key and App isolation (`~/.config/fabrica/pools/<owner>-<repo>/`), `--name <name>` to add a single agent, or see [`fabrica pool` in the CLI Reference](./cli.md#fabrica-pool) for all flags.
* **Manual machine-user PAT alternative:** Supply a dedicated per-agent fine-grained `GH_TOKEN` (never exposed to `copilot` subprocesses) with repository write permissions for `Contents`, `Issues`, `Pull requests`, and `Actions`. Ensure each agent's local clone uses an HTTPS `origin` remote (`https://github.com/<owner>/<repo>.git`) so the runner can push feature branches cleanly.

### Publishing workflow edits

Before making an issue eligible, a maintainer can declare that the solution **must** edit `.github/workflows/`. Add the issue number to the existing `agents` section of `.fabrica/config.yml` on the default branch, or to the trusted `--config` used by each runner for this repository:

```yaml
agents:
  workflow_edit_issues: [217, 250]
```

Upgrade all runners together. The [list](./cli.md#required-workflow-edits) defaults to empty on new and existing installations. No GitHub provisioning, new labels, App grant changes or `onboard` rerun are needed. An issue mentioning a workflow, a `require-human-merge` label or a reserved path alone does not trigger the check. Remove completed or incorrectly scoped entries from the trusted list.

After a `ready` verdict, check the runner's `workflow_push.checked` event for the issue and agent:

* `verified`: The single HTTPS origin push URL targets this GitHub.com repository without an HTTP extra header. Both the publishing App's current repository token and its live installation have `contents: write` and `workflows: write`. Stage 3 can proceed. `actions: write` alone is not enough.
* `missing`: The installation or token lacks the workflow grant. Look for `workflow_push_missing` on the issue.
* `unknown`: Look for `workflow_push_unknown`. Check the push destination, installation and API availability. SSH, alternate credentials and static `GH_TOKEN` do not prove the grant, even if ordinary pushes succeed. The read-only stage App is not the publisher.

For either stop, verify **no Stage 3 launch**, one `needs-human` handoff and a released backlog owner. Keep the hold while a human with workflow access opens a linked PR, or arrange for only an already authorized writer to claim the issue before unassigning the human and removing `needs-human`. Other work can continue. Do not broaden pool grants. A later push rejection still follows `git_push_failed`; [review and manual workflow merge](#8-stage-6-human-merge-gate-and-human-recovery) still apply.

Sum `prevented_stage3_launches` on `workflow_push.checked` events (one per stop, zero for verified). This counts launches, **not credits saved**. Readiness already ran. Replay the two blocked fixtures and the verified path with `cargo test --locked -p fabrica-agent stage3_remote_branch`.

### Configure a machine-user pool

Give each agent its own `GH_TOKEN`. For two machine users, put the same complete roster in `.fabrica/config.yml` on `origin/<default>`:

```yaml
agents:
  trusted_logins: [agent-alpha, agent-beta]
```

List **every automated agent and no human reviewers**. A single non-bot agent can use `[]` because self is implicitly trusted. Include self in the shared roster so both the original and substitute reviewers are explicitly listed for [substitute re-review](#review-dismissal-access).

Alternatively, set `FABRICA_TRUSTED_AGENT_LOGINS=agent-alpha,agent-beta` in both runners' environments or pass `--trusted-agent-login agent-alpha --trusted-agent-login agent-beta` to both `doctor` and `run`. [Flags replace the environment list, which replaces `agents.trusted_logins`](./cli.md#trusted-agent-logins). Only the default branch or an explicit trusted `--config` file supplies the roster, never an implicit PR checkout.

Run `fabrica doctor` online under each identity with the same overrides as `fabrica run`. Expect **one trusted peer** per runner in this example. Check the names as well as the count: a non-bot passes even with no peers. An incomplete roster affects more than cross-agent Tier 1 markers:

* A non-bot user's verified write access can satisfy general marker trust, but does not identify automation. Like `[bot]` accounts, listed machine users with active `CHANGES_REQUESTED` reviews remain eligible to re-review even at approval quorum. An omitted peer's blocker can instead trigger a human escalation.
* Fabrica excludes self and listed agents from human owner selection and human review requests. They cannot issue Tier 2 commands such as `/fabrica approve-split`, satisfy [Stage 6a human approval](#8-stage-6-human-merge-gate-and-human-recovery) or reset retry windows. An omitted machine user with write access could be treated as human.
* Stage 5a can auto-apply suggestions only from explicitly listed peers other than self and the PR author. It verifies the `fabrica:suggestion` marker against the current head, line range and payload hash. Auto-application also requires `review.auto_apply_peer_suggestions`, a configured local check and non-reserved paths. Human suggestions are hints only.

### Review dismissal access

On a corrected, Ready PR with `needs-review`, an available trusted peer can claim an open review slot without waiting for the original agent. An approval alone does not clear a change request. Only the substitute's runner can attempt [single-review dismissal](https://docs.github.com/en/rest/pulls/reviews#dismiss-a-review-for-a-pull-request) after verifying every earlier pool finding and confirming its own published approval on that head. No onboarding, `doctor` or pool command attempts a dismissal.

* **Fresh onboarding:** GitHub accepts an installation token with [Pull requests: write](https://docs.github.com/en/rest/authentication/permissions-required-for-github-apps#repository-permissions-for-pull-requests) (`pull_requests: write`). `fabrica onboard` and `fabrica pool provision` already request this for each write App. Confirm the target repository is selected. The shared read-only App cannot dismiss reviews.
* **Existing pools:** Run `fabrica pool status --repo <owner>/<repo>` with the pool's usual `--per-repo` or `--pool-dir` selection. Check each write App's installed repository access and **Pull requests: Read and write** grant in GitHub's installed App settings, not just the registration manifest. An installation owner must review pending permission changes. No new grant or re-registration is needed for a conforming pool.
* **Repository policy:** Installation checks do not prove dismissal authority. Have a repository administrator inspect the PR base branch's effective rules and [review dismissal restrictions](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches). GitHub documents that on protected branches the actor must be an administrator or permitted to dismiss reviews. A people/team restriction may exclude the App. Dismissing stale approvals on push does not grant this authority. Never grant administration, add a bypass, weaken protection or dismiss a live review to test access.

**Upgrade and verify:** Update the runners together. No new provisioning or configuration switch is required. Rerunning `fabrica onboard` on an already conforming repository needs no changes for this feature. Verify the effective `agents.trusted_logins` includes both reviewers and only dedicated pool accounts. `fabrica pool env` supplies the write-agent roster; refresh each runner's environment after roster changes. Without explicit trust, normal original-reviewer recovery remains. Do not list human reviewers or unrelated Apps.

On the next eligible fix, compare `## Prior finding verification` in the substitute's review with the PR timeline and `review.dismissal` runner event. Match `pr_number`, `head_sha`, `original_reviewer`, `review_id`, `review_sha`, `substitute_reviewer` and `approval_id`. For `verified`, confirm GitHub shows the original review as dismissed by the substitute. A second required vote, a human blocker, failed CI or required human sign-off still prevents automated merge.

For `denied_or_unsupported`, report the repository, PR, review ID and `status_code` to the operator. For `unknown`, `stale` or `already_superseded`, inspect the PR timeline and refresh the head and **all** review pages. A new push, newer request or absent review is not proof of dismissal. Do not retry the write, switch targets or resolve conversations as a substitute. Bring the original reviewer back to re-review any remaining request, or have an authorized human reconcile it. With no active claim, `polling.blocking_reviewer_timeout_seconds` still bounds the wait. Restarting the substitute does not replay an approval as dismissal authority.

### Blocking reviewer timeout

The author counts only the current uninterrupted review window. The timer starts no earlier than the latest `needs-review` application, return to Ready, reopening or release of `needs-human` on the PR or linked issue. For example, if you restore `needs-review` at 16:47:19 and release the issue at 16:47:22, the default one-hour timeout cannot expire before 17:47:22, even on the same commit.

A later blocking review, verified author feedback, authorized PR reset or required external CI completion moves the start forward. An active review claim prevents escalation. Polls and restarts reuse GitHub timestamps; they do not restart the timer. If the runner cannot establish the window, inspect `review.blocking_timeout_deferred` and its `reason` alongside both GitHub timelines. The runner rechecks both histories before escalating.

### Recovering a paused peer verification

`review_verification_unrenderable` means the substitute could not start a complete review. The runner removes `needs-review`, places `needs-human` on the PR and attempts the same hold on the linked issue. Check both labels. No approval or dismissal occurred. Restarting the runner or increasing `limits.max_review_failures` does not fix the input.

1. Compare the PR diagnostic with the latest head. Check the full review and reply inventory, trusted reviewer roster and built-in review template (appendices are supported, replacement is not). Never delete evidence to fit. If the inventory cannot be verified, involve the original reviewer or an authorized human.
2. For overflow, compare required and allowed UTF-8 bytes. Under [ADR 0029](./adrs/0029-bounded-peer-verification.md), substitute reviews allow twice `prompts.budgets.pr_diff_bytes` (131,072 by default). Framed targets and history share `comments_bytes` (49,152). The complete prompt must still fit `total_prompt_bytes` (196,608). Split the change or review the indicated budget on the trusted default branch against the model's capacity. Deploy updated runners across the pool before requeueing.
3. Confirm the PR is Ready, the latest head has green CI and no unrelated hold or live claim remains. Restore `needs-review` on the PR, then [release the PR hold](#releasing-a-paired-hold). The PR removal resets the retry window, including failures recorded by older runners. Keep the issue open and preserve author ownership.
4. Verify a fresh claim and commit-pinned review on that head. For substitution, check the published evidence and [dismissal results](#review-dismissal-access). A new push or a cleared hold is not approval.

### Cross-model family diversity

By default, implementation and all other non-review stages inherit `models.default: gpt-6.3-astra`. Independent peer code review uses `models.review: gemini-4-neon`. Existing configuration files are not rewritten. To adopt these defaults, set those two values in `.fabrica/config.yml` and remove any stage overrides you no longer need.

For per-container overrides, see [configuration precedence](./cli.md#configuration-precedence). `fabrica doctor` and `fabrica run` warn when implementation and review resolve to the same model family.

## 4. Shared read-only GitHub App provisioning

To enable live read-only `gh` CLI queries inside Copilot stages without exposing write tokens ([ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md) and [ADR 0005](./adrs/0005-outer-runner-runtime-packaging-and-adoption.md)):

1. **Automated default (recommended):** `fabrica pool provision --count 3` provisions one shared GitHub App (`<prefix>-readonly`, private key at `readonly.pem`, mode `0400`) alongside the write agent Apps. It requests `metadata: read`, `contents: read`, `issues: read`, `pull_requests: read`, `actions: read`, `checks: read` and `statuses: read`. Fabrica verifies that the installation is strictly read-only. Missing `statuses: read` on an older App only warns when Commit Status polling is enabled. Never grant this App `checks: write`.

   `fabrica pool env` emits `FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE` (or `FABRICA_RO_APP_KEY_PATH` in `--format dotenv`). Existing pools can add the read-only App non-destructively via `fabrica pool provision --readonly-only` (or opt out with `--skip-readonly`).
2. **Manual alternative:** Register one shared GitHub App using the reference manifest in [deploy/github-app-manifest.readonly.json](../deploy/github-app-manifest.readonly.json), install it on participating repositories, and supply `FABRICA_GITHUB_READ_APP_ID` + mode-`0400` `FABRICA_GITHUB_READ_APP_KEY_FILE=/run/secrets/fabrica-ro-app.pem` in each agent container. Never commit keys into `.fabrica/config.yml` or bake them into container images.
3. For small setups without a read-only GitHub App, a strictly read-only fine-grained PAT (`github_pat_...`) may be provided via `FABRICA_GITHUB_READ_TOKEN`; classic (`ghp_`) and OAuth (`gho_`) tokens are rejected at startup.

### Default-branch CI evidence

Migration `0016` queues `feature_delivery` PRs from `pr.merged` or `pr.merged_reconciled` events and merged issue lifecycles, including human merges without a Stage 6 handoff. New events and lifecycle updates enter the same queue, once per repository and PR. The telemetry API's read-only GitHub reconciler respects the repository allowlist. No webhook, runner change, new permission or `fabrica onboard` write is needed. Without read credentials the queue waits.

The worker verifies the PR's base repository, current default branch, merge actor, timestamp and SHA, unique PR association and first parent. It supports a single Actions `push` run of `.github/workflows/ci.yml` or `ci.yaml` on that branch and SHA. The applicable jobs are the complete attempt-specific job lists of that workflow, including matrix names. Other workflows, PR heads, merge groups, duration baselines and nearby commits cannot supply a pass. A custom workflow without this convention has no measured result.

At startup and every five minutes the worker takes up to four due PRs across repositories. Each uses at most nine REST reads before authentication retries: PR, association, commit, run list and up to five attempts. Collections must fit one 100-item page. Ambiguity, missing attempts or overflow prevent measurement. Authentication and throttling failures stop the batch. Look for `merge_ci` diagnostics in server logs. Failed reads retry after an hour, retaining prior observations as incomplete. Successful reads revisit the first day hourly and at the 24-hour boundary, then weekly until a read at age 30 days or later. Unverified candidates retry weekly. Restarting resumes the persisted schedule.

To verify access, check the shared App installation or fine-grained token for read access to Metadata, Contents, Pull requests and Actions on the repository. If missing, the App owner must request those read permissions and the installation administrator must approve them. Compare a known merged PR and its push run in GitHub with the following read-only query on the telemetry database:

```sql
SELECT repo, pr_number, checked_at, next_check, evidence
FROM merge_ci WHERE repo = 'sample/widget' AND pr_number = 7;
```

Replace the sample key. A null `checked_at` means queued. Check `delivery.sha`, `delivery.default_branch`, `run.run_id`, job IDs, attempts and `source_through`. `read_failure` must be null. No run means missing evidence, not success. [ADR 0032](./adrs/0032-delivery-efficiency-analytics.md) counts a failing or timed-out job in the first 24 hours once per merge even after a successful rerun. Both the observation watermark and reporting cutoff must reach that boundary. Later reruns remain visible but do not change the measured result. Cancelled, skipped-only, incomplete and pending results are not passes.

Compare matching logical jobs only with the exact first parent. Its initial CI may finish after the child merges, but must finish within the parent's own 24-hour window. A retry must turn green before the child merges to establish a recurrence. A repeated failure is not proof of a new regression.

### Maintainer-confirmed regressions

Use the **original merged PR's Conversation tab**. Post a new, unedited top-level comment containing only the following line, replacing the sample repository, PR, merge SHA, incident ID and evidence SHA:

```text
/fabrica-regression confirm sample/widget#7 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa INC-9 reproducer=cccccccccccccccccccccccccccccccccccccccc
```

Use the verified [default-branch merge](#default-branch-ci-evidence), not the PR head. Supply a stable, case-insensitive incident ID (1-64 ASCII letters, digits or hyphens, starting with a letter or digit). Use `reproducer=` for a commit demonstrating the defect or `verified-fix=` for a fix you verified. Both SHAs must be full lowercase hashes. The worker checks that the distinct evidence commit resolves in the same repository. The maintainer attests to what it demonstrates; the service does not run code or infer causation.

Only a non-agent GitHub `User` with live `write`, `maintain` or `admin` permission can confirm or withdraw. Set `FABRICA_TRUSTED_AGENT_LOGINS` on the telemetry service to exclude pool accounts, including user-based agents. Bots cannot confirm. Quoted, indented, fenced or commented examples, mentions, labels, red checks, review findings, follow-ups, fixes and reverts alone do not count.

To correct a false attribution, **append** a withdrawal for the same merge and incident, even after the deadline:

```text
/fabrica-regression withdraw sample/widget#7 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa INC-9
```

Do not edit or delete the original. To replace evidence, post a fresh confirmation within the window. The latest eligible decision by GitHub creation time, then comment ID, wins per incident and original merge. A confirmation at merge counts; one exactly seven elapsed days later or beyond is diagnostic only. Late imports and withdrawals revise the original UTC merge, not the import period.

Migration `0020` automatically queues verified deliveries, including those no longer checked for CI. The existing read-only App or token needs Metadata, Issues or Pull requests, and Contents read access. No onboarding write, webhook or additional permission is needed. Without read credentials, reconciliation stays disabled. The repository allowlist applies. At startup and every five minutes, the worker takes up to four due PRs, reading up to 20 pages of 100 comments, four distinct collaborator permissions and four evidence commits per PR before authentication retries. It revisits hourly through the deadline, then weekly for corrections. Gaps retry hourly. Authentication and throttling stop the batch.

Verify with a read-only database query:

```sql
SELECT repo, pr_number, regression_checked_at, regression_next_check, regression_evidence
FROM merge_ci WHERE repo = 'sample/widget' AND pr_number = 7;
```

Compare `delivery.sha` and `delivery.merged_at` with GitHub and `reports` with the PR's `#issuecomment-<comment_id>` links, actors, UTC times, incident IDs and decisions. Reports are source records, not a count. A null `regression_checked_at` means not yet read. Before the deadline, evidence is immature even if a positive is already visible. Afterward, missing or early `source_through` means missing coverage. The watermark uses the earlier of read start and GitHub's first-page clock. Incomplete pagination, ambiguous commands, edited attestations or unavailable corroboration cannot establish a negative. Failed reads retain prior observations without coverage; check `regressions` reconciliation warnings. Only complete coverage through the deadline with no standing in-window confirmation means **no recorded confirmation**, not proof of no defect.

### Seven-day default-branch reversals

Migration `0021` queues every [verified delivery](#default-branch-ci-evidence), including retired CI rows. The existing telemetry reconciler uses its repository allowlist and read-only App or fine-grained token (Metadata, Contents and Pull requests). No `fabrica onboard` change, webhook, write permission or runner action is required. Without read credentials the queue waits. Dashboard requests do not contact GitHub for this evidence.

The worker pins the repository's actual default-branch tip and walks first parents back to the original merge. It verifies the original SHA and parent. Opposite line counts or a `This reverts commit` reference can prompt inspection but prove nothing. The before and after Git trees must swap, or their complete changes to paths, modes and object IDs must match in reverse, allowing unrelated intervening commits. A title, mention, open PR, side branch or backport cannot establish a landing.

The reversal needs a unique closed PR with that exact merge commit on the same repository and default branch. Its GitHub `merged_at`, not the author, committer or discovery time, must fall in `[original merge, original merge + 168 hours)` UTC. Direct pushes without a verified landing time remain unresolved. Count `history.first` once for the **original** delivery even after another reversal or reapplication. `history.later` is diagnostic only. Neither confirms a regression.

A partial inverse is not a hit. A candidate that reverses only part of the change, or names the original SHA in a revert message and edits an original path without restoring it exactly, remains unresolved unless its verified landing is at or after the deadline. A misleading revert message that touches only unrelated paths does not affect coverage.

At startup and every five minutes, the worker takes up to four due deliveries. Each pass reads one GraphQL history page of at most 100 commits per delivery and inspects at most four candidates (up to ten recursive tree reads and four PR association reads before authentication retries). It checkpoints the next first parent and tentative evidence together. A restart resumes the pinned scan.

Completed reads repeat hourly through the deadline and weekly afterward to pick up late or corrected evidence. The first complete, covered scan at age 30 days or later retires the delivery (`reversal_next_check` becomes null). Scans with unresolved candidates and no hit continue weekly. Read failures and missing or early watermarks retry hourly; throttling or authentication failures stop the batch. Check `reversals` warnings and inspect the database read-only:

```sql
SELECT repo, pr_number, reversal_checked_at, reversal_next_check, reversal_evidence
FROM merge_ci WHERE repo = 'sample/widget' AND pr_number = 7;
```

Compare `delivery`, `history.head` and `history.first` with the default branch, original and reversal PRs, commit parents and UTC landing times. A null `reversal_checked_at` means queued. `history.source_through` uses the earlier of read start and GitHub's clock when the tip was pinned. It bounds completeness, not the landing times of commits already on that tip.

A young merge is immature even with a hit. After seven days, an unfinished initial walk, `read_failed`, truncated trees, broken ancestry or a missing or early watermark means unknown. A negative requires complete coverage through the deadline, no hit and no `history.unresolved` witness. A healthy refresh keeps the last complete snapshot in effect until the new walk finishes. Tentative `pending` observations are not results. A corrected delivery identity clears the evidence and requeues even a retired delivery.

### Optional shared App webhook

Polling remains the default. **Behind NAT**, run `fabrica run` without `--wakeup-url` and leave App hooks inactive. Allow outbound GitHub access; open no inbound ports. The runner discovers work and checks external CI on its own timers. Optional telemetry can still reconcile by outbound REST.

[ADR 0024](./adrs/0024-github-app-webhooks.md) uses **one receiver and secret per shared read-only App across all installations**, not one per repository or writer. Use a separate receiver configuration and secret for each App. Provisioning does not deploy a receiver, grant more permissions or change runner startup. `fabrica onboard` never enables or rotates hooks.

**Receiver activation:** On a fresh installation or upgrade without [webhook settings](./cli.md#telemetry-api-webhook-configuration), verify that `POST /v1/webhooks/github` returns `404` on the private listener. No new secret or public route is required. Rerunning `fabrica onboard` leaves the App subscription and receiver settings unchanged.

To opt in, use one API process for ingress, [private wakeups](#private-repository-wakeups) and recovery against a persistent database. Keep the shared read-only App ID and PEM configured for REST, or use a dedicated read-only GitHub token. Confirm the App owner has granted read access to every allowed repository. The API validates local credential material without contacting GitHub at startup; verify actual access with a successful sweep. Mount the separate webhook secret read-only and supply the App, installation and repository IDs from GitHub, for example:

```shell
fabrica-telemetry-api --database-url ./fabrica-telemetry.db \
  --webhook-app-id 123 --webhook-secret-file /run/secrets/github-hook \
  --webhook-repo 456:789:demo/widget --webhook-repo 456:790:demo/tools
```

For an explicitly configured receiver, proxy only that POST route over HTTPS, preserving headers and body bytes. Limit unencoded `application/json` to 1 MiB, bound concurrency and set a request timeout. Keep the UI, SSE and ingest routes private. Use the shared App's webhook secret, never writer credentials. Neither a bearer token nor `--allow-insecure-no-auth` replaces `X-Hub-Signature-256`. Allowlist installation and repository ID pairs with exact canonical names; REST discovery grants no access.

Receipt acceptance does not mean the dashboard has updated. The API signals the worker and publishes a live hint only after commit. Restarting with the same database recovers committed receipts without repeating live hints. Failed projections retry on the next active tick (default 60 seconds).

**REST recovery:** The telemetry reconciler checks active work and human handoffs at startup and every `--reconciler-active-interval` (60 seconds by default). For each repository with healthy processing and a newly accepted delivery within the last `--reconciler-sweep-interval` (300 seconds by default), it runs that check with the sweep instead. It still checks linked PRs when the issue is unchanged. Pending receipts and timeline repairs keep the active schedule. Failures or a full sweep interval of silence restore ordinary polling. Pings, rejections, duplicates and traffic in other repositories do not extend the interval. Runner timers are unchanged.

**Historical topology:** When the reconciler is enabled, each active tick also backfills up to 100 pending issue traces and workflow runs across the configured repositories using local evidence only. After an upgrade, check `SELECT repo, COUNT(*) FROM workflow_units WHERE has_runner_telemetry IS NULL GROUP BY repo` for remaining work. A false flag means processed but untracked. Check `telemetry.reconciliation_failed` for `topology_queue` or `topology_backfill` if progress stalls. Failed units retry after the worker reaches the end of the queue.

Migration `0014` stores each repository's REST boundary in `github_sweeps`. The first sweep pins a 3,600-second lookback. After an outage, restart against the same database: the next sweep follows GitHub pages from the last complete sweep's start minus 30 seconds, even across a longer gap. A failed page or issue write leaves the boundary in place. Successful writes are safe to replay. Check read permissions and quota on repeated failures; do not move the boundary to a delivery timestamp.

Keep the API's stderr private. On active ticks, `telemetry.webhook_outcomes` reports cumulative `accepted`, `duplicate`, `ignored`, `rejected` and `failed` requests since startup. A rising failed count or `telemetry.webhook_failed` warrants checking capacity, timeouts and storage before redelivery. `telemetry.webhook_queue.oldest_pending_age_ms` includes retries across the store and `telemetry.webhook_processing.projection_lag_ms` measures receipt to last successful completion per repository. A null value means no pending receipt or no completed sample, respectively. Look for `telemetry.reconciliation_failed` with the operation and reason. Verify `telemetry.rest_sweep.last_synced_at` or `repo_sync` on the private `/v1/health` advances only after a complete sweep, not after receipt or an active check. No payload or response body is needed for diagnosis.

No additional provisioning is required. To verify a human handoff, inspect `/v1/issues/{n}/timeline` for `pr.merged_reconciled` on the linked issue. Expect `issue.completed_reconciled` only after the issue itself closes. A submitted GitHub review is timeline evidence, not a runner approval.

**New read-only App:** Prepare an HTTPS receiver and a private output directory outside Git first. Preview the subscription, then repeat without `--dry-run` and confirm creation and installation in GitHub. Omit `--readonly-only` to provision writers too; their hooks remain inactive.

```bash
fabrica pool provision --readonly-only --dry-run \
  --webhook-url https://receiver.example/v1/webhooks/github \
  --webhook-secret-file "$HOME/.config/fabrica/receiver/github.key"
```

Mount the generated `0600` file read-only at the receiver, not in runner containers. Never put it in arguments, `pool.json`, `pool env` or repository configuration. Restrict the receiver to the intended installations and repositories. For additional installations or repeat provisioning, omit both [webhook flags](./cli.md#fabrica-pool); Fabrica reuses the App without changing delivery.

**Existing App or failed setup:** If the secret is missing or could not be saved, disable the webhook until repaired. Do not register again. As the App owner, open **Settings > Developer settings > GitHub Apps > Edit** for the shared read-only App. Under **General > Webhook**, clear **Active** while configuring or rotating the HTTPS URL and a new high-entropy secret at both ends. Keep SSL verification enabled. Under **Permissions & events**, subscribe only to `issues`, `issue_comment`, `pull_request`, `pull_request_review`, `check_run`, `check_suite` and `workflow_run`. Follow the rollout below before enabling delivery.

### Webhook rollout and rollback

#### Automated evidence without GitHub

Run from the repository root on Unix. The [two-agent rehearsal](../crates/fabrica-runner/tests/support/webhook_parity.rs) compares polling with signed App requests through the API router and authenticated SSE frames delivered to the runner's wakeup port. It checks fresh reads before the deadline, pending external CI despite a completion hint, subscriber loss, claims, review, human handoff and backlog cleanup. The [API binary rehearsal](../crates/fabrica-telemetry-api/tests/store_conformance/webhook_api.rs) replays that handoff on a fixed clock, delivers a duplicate merge and an older label, rejects an oversized closure and restarts without ingress. It checks the pre-outage REST boundary, identical final lifecycles and one merge and completion each. No production credentials, public endpoint or live GitHub calls are involved.

```bash
cargo test --locked --no-default-features -p fabrica-runner --test peer_review_convergence webhook_parity
cargo test --locked --no-default-features -p fabrica-telemetry-api --test store_conformance webhook_parity -- --nocapture
```

SQLite runs locally. For both stores, set `FABRICA_TEST_POSTGRES_URL` to a [disposable PostgreSQL 16+ database](./development.md) with schema creation rights before the second command, as in [CI](../.github/workflows/ci.yml). A skipped PostgreSQL case is **not** evidence of a pass on that backend.

For local event inspection only, `gh webhook forward --repo=demo/widget --events=issues,pull_request --url=http://127.0.0.1:9000/capture` forwards repository or organization hooks to a disposable private collector, **not GitHub App deliveries**. Use the isolated signed tests above or a disposable App and test repository with a certificate-verified HTTPS tunnel restricted to the single POST route. Never disable HMAC or reuse production secrets.

#### Stage a paused receiver

The [Compose override](../deploy/compose.webhook.example.yml) is not loaded by the [base example](../deploy/compose.example.yml). It reuses the API's loopback port and database, removes `--allow-insecure-no-auth` and starts **paused**. It does not subscribe runners. Keep one API process for ingress and private SSE: shared PostgreSQL does not fan out live hints across replicas.

1. Keep App delivery off while staging. For a new manifest that activates delivery immediately, pause it in App settings after exchange and plan to backfill the setup gap. Start with a successful polling-only sweep. Use the [observability profile](#start-the-local-compose-observability-profile) with distinct ingest and read tokens. Set `FABRICA_GITHUB_READ_APP_ID`, `FABRICA_RO_APP_KEY_PATH` and `FABRICA_TELEMETRY_WEBHOOK_REPOS` (for example `456:789:demo/widget`). Check the [ID and REST coverage rules](./cli.md#telemetry-api-webhook-configuration).
2. Set `FABRICA_WEBHOOK_SECRET_PATH` to the **host path**, not the value. Only the API gets `/run/secrets/github-hook`. File-backed Compose secrets can retain host ownership and mode: provision an owner-only file readable by container UID `10001` and check the read-only App PEM separately. Never grant group or world read access. Protect the environment file and do not print rendered secrets.
3. Validate the merged configuration and start only the API. Verify private health, an advancing sweep, `404` on the paused POST and no public API port.

```bash
compose=(docker compose --env-file deploy/.env -f deploy/compose.example.yml
  -f deploy/compose.webhook.example.yml --profile observability)
"${compose[@]}" config --quiet
"${compose[@]}" up -d telemetry-api
"${compose[@]}" exec telemetry-api fabrica-telemetry-api healthcheck
```

Use the standalone [host Caddyfile](../deploy/Caddyfile.webhook.example), **not** the dashboard proxy. Set `HOOK_HOST` to the callback hostname, `HOOK_CHAIN` and `HOOK_KEY` to a trusted full certificate chain and its key, and `FABRICA_TELEMETRY_PORT` to the same loopback port as Compose (default `8080`). Validate with `caddy validate --adapter caddyfile --config deploy/Caddyfile.webhook.example`. The example binds loopback until you explicitly set `HOOK_BIND` to the intended interface. Have the proxy operator publish only HTTPS on port 443, maintain certificate renewal and keep GitHub SSL verification enabled. No App key, hook secret or bearer belongs at this proxy.

The proxy passes only exact `POST /v1/webhooks/github`, without decoding, rewriting or resigning the body. It preserves GitHub event, delivery and signature headers, caps requests at 1 MiB, limits concurrent upstream requests to 16 and bounds read, dial and response times. Keep diagnostics private and do not log bodies or signatures.

#### Optional live canary and go/no-go checks

1. Verify the hostname and certificate chain without skipping verification. Expect `404` externally for `/`, `/v1/health`, `/v1/stream/events`, `/v1/ingest/events` and GET on the hook. Set `FABRICA_TELEMETRY_WEBHOOK_PAUSED=false` and recreate the API. An unsigned JSON POST must return `401`. **Stop** on any exposed private route, signature bypass, failed sweep or unexpected mount.
2. With operator approval enable the shared App subscription. In **Advanced > Recent Deliveries** verify a signed ping (`204`), then a supported change (`202` after commit within ten seconds). Select the same delivery and **Redeliver**: expect `204`, a duplicate count and no second hint or milestone. Ignored actions also return `204`; a ping alone does not prove repository authorization.
3. Opt in one trusted runner using [private repository wakeups](#private-repository-wakeups) and a separate private HTTPS origin pointing to this same API. The read bearer grants **API-wide** access, not just the filtered repository. Verify fresh discovery and watched-head CI reads, normal polling after disconnect and no claim or approval from a notification alone. Expand only if the queue drains, REST stays current and the linked handoff has exactly one merge and one completion after closure.

GitHub does not automatically retry failures. For `503` or timeouts, check private diagnostics and storage, correct the cause, then redeliver manually or let REST recover. For `401` check the secret and unmodified bytes; for `403` verify IDs and canonical name. GitHub can omit large events and some external checks or legacy statuses have no matching delivery. For omissions or `413`, rely on runner polling and the next complete REST sweep, not retries of an oversized body. Never advance a cursor by hand.

#### Drain, rotate or roll back

1. Disable the subscription in App settings first. Set `FABRICA_TELEMETRY_WEBHOOK_PAUSED=true`, recreate the API with the same database, credentials and allowlist, and verify `404`. Keep recovery running until both queries return zero. If blocked, repair REST access or storage before proceeding; a partial read or `304` cannot retire a pending repair.

   ```sql
   SELECT COUNT(*) FROM github_webhook_deliveries WHERE completed_at IS NULL;
   SELECT COUNT(*) FROM github_timeline_repairs;
   ```

2. Confirm normal active reconciliation resumes after a sweep interval without new deliveries. Verify a successful sweep covers the gap on each repository. **To rotate**, replace the secret in App settings and at the receiver while paused, recreate the container to remount it, then unpause, reactivate, verify a signed change and backfill through the rotation interval.
3. **To roll back**, withdraw the public route and recreate the API with only the base Compose file and `--profile observability`, keeping its database, private read/ingest authentication, REST credentials and repository coverage. Remove all webhook settings including the pause flag and mount. Restart runners without `--wakeup-url` or the runner read bearer. Verify the private POST returns `404`, ordinary discovery and external CI polling continue, and `/v1/health` reports fresh `repo_sync` after a sweep. No GitHub ownership, runner state or dashboard migration is needed.

## 5. Multi-agent container deployment and egress sandboxing

[deploy/compose.example.yml](../deploy/compose.example.yml) provides a reference 1:1 container-per-identity pool template built on [deploy/Dockerfile](../deploy/Dockerfile):

* **Strict 1:1 container isolation:** Every agent runs in its own container as non-root user `fabrica` with a dedicated `/work` volume (`alejandro_work`, `beatriz_work`, `carlos_work`). Never share mutable worktrees, `GH_CONFIG_DIR`, or writable `HOME` directories across agents.
* **Cross-host duplicates:** Run only one replica per `(repo, agent)`. New and upgraded runners use the existing Git contents grant; no onboarding changes or pre-created refs are needed. Stop older runners before starting replacements because older versions do not hold a lease. Keep the [runner lease enabled](./cli.md#fabrica-run) across hosts. Different agents or repositories use independent leases.
* **Verify the lease:** Look for `lock.acquired` with `scope: runner` and use its `lock_ref` (without `refs/`) in `gh api repos/OWNER/REPO/git/ref/REF_PATH --jq .object.sha`. The SHA advances every 60 seconds by default, including during Copilot stages. After `SIGTERM` or `SIGINT`, look for `lock.released` with `verified: true` and a missing ref.
* **Recovery:** A replacement waits for an unconfirmed holder to release, renew or expire. Renewal confirms a live duplicate: exit `78` reports the holder's `run_id` and expiry. After a crash an unchanged ref is reclaimed automatically once GitHub's clock passes the TTL plus grace (180 + 5 seconds by default). A proven dead holder of the same local lock can be replaced immediately. Do not delete the ref manually. A missing ref, rejected renewal or exhausted safety margin stops the owner with exit `1`.
* **Layering project toolchains:** Repositories whose `checks.local_command` requires language SDKs (Rust, Node.js, Python, Go, .NET, Java) should either extend `FROM ghcr.io/<owner>/fabrica-agent:vX.Y.Z` or embed `/usr/local/bin/fabrica` via `COPY --from=ghcr.io/<owner>/fabrica-agent:vX.Y.Z /usr/local/bin/fabrica /usr/local/bin/fabrica` into an existing project container alongside `git`, `gh`, and `copilot`.
* **Container egress and sandboxing controls:**
  * Run with `security_opt: [no-new-privileges:true]`, `cap_drop: [ALL]`, and explicit memory/CPU/PID limits (`mem_limit`, `cpus`, `pids_limit`).
  * Enforce egress controls (host firewall, egress proxy, or Kubernetes `NetworkPolicy`) permitting outbound HTTPS only to `github.com`, `api.github.com`, `api.githubcopilot.com`, and approved package registries while denying cloud instance metadata (`169.254.169.254`) and internal corporate networks.
  * When a container runtime does not permit nested `copilot --sandbox`, set `FABRICA_COPILOT_SANDBOX=false` explicitly and rely on the container's non-root filesystem, capability drop, and egress network isolation per [ADR 0005](./adrs/0005-outer-runner-runtime-packaging-and-adoption.md).
* **Graceful shutdown:** Configure `stop_grace_period: 30s`. On `SIGTERM`/`SIGINT`, `fabrica run` stops polling, terminates active `copilot` process groups cleanly, releases `refs/fabrica/locks/backlog` if held, and exits. Restarted containers resume cleanly from GitHub state in Stage 1 Tier 1.

## 6. Local observability and `fabrica-telemetry-api` shipping

By default, Issue Agents run completely stateless with `observability.telemetry_api_url: null` and require no telemetry service. When you want live fleet liveness, persisted events/metrics, and queryable timelines locally ([ADR 0007](./adrs/0007-telemetry-database-state-ledger-and-outbox.md)), run `fabrica-telemetry-api` backed by SQLite and wire `FABRICA_TELEMETRY_API_URL` + `FABRICA_TELEMETRY_INGEST_TOKEN` into your pool via `fabrica pool env`.

### Start `fabrica-telemetry-api` with local SQLite

1. Generate a high-entropy bearer token in your shell (never commit tokens into `.fabrica/config.yml` or tracked files):

   ```bash
   export FABRICA_TELEMETRY_INGEST_TOKEN="$(openssl rand -hex 32)"
   export FABRICA_TELEMETRY_API_URL="http://127.0.0.1:8080"
   ```

2. Build and start `fabrica-telemetry-api` bound to loopback with SQLite (WAL mode) and automatic forward-only migrations:

   ```bash
   cargo run --release --package fabrica-telemetry-api -- \
     --bind 127.0.0.1:8080 \
     --database-url "${XDG_DATA_HOME:-$HOME/.local/share}/fabrica/telemetry.db"
   ```

   `fabrica-telemetry-api` reads `FABRICA_TELEMETRY_INGEST_TOKEN` from the environment (or `--ingest-token`) and enforces bearer authentication on `/v1/ingest/*` and read routes (optionally split via `FABRICA_TELEMETRY_READ_TOKEN`). To enable background GitHub timeline reconciliation for multi-agent issue timelines, also export `FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE` (or `FABRICA_GITHUB_READ_TOKEN`).

### Wire telemetry shipping through `fabrica pool env`

`fabrica pool env` resolves `FABRICA_TELEMETRY_API_URL` and `FABRICA_TELEMETRY_INGEST_TOKEN` from CLI flags, operator environment variables, or an optional `"telemetry"` block in your local mode-`0600` `~/.config/fabrica/pools/shared/pool.json`:

```json
{
  "telemetry": {
    "api_url": "http://127.0.0.1:8080",
    "ingest_token": "<generated-token>"
  }
}
```

Keep `pool.json` outside Git with mode `0600` (`chmod 600 ~/.config/fabrica/pools/shared/pool.json`). `fabrica pool status` prints only the configured URL and `ingest token: configured` (never the raw token).

* **Local single-agent shell or `./tools/run-agent`:**

  ```bash
  eval "$(fabrica pool env --name alejandro)"
  fabrica run --log-format pretty

  # Or via the self-updating local supervisor (automatically calls fabrica pool env):
  ./tools/run-agent --agent alejandro --log-format pretty
  ```

* **Multi-agent Docker Compose (`deploy/.env`):**

  ```bash
  fabrica pool env --format dotenv > deploy/.env
  chmod 600 deploy/.env
  ```

  To temporarily disable telemetry shipping without editing `pool.json`, pass `--no-telemetry` to `fabrica pool env`. For containerized observability deployments using Docker Compose `--profile observability` and reverse-proxy dashboard authentication, see [Section 7](#7-observability-dashboard-and-telemetry-api) and [ADR 0008](./adrs/0008-observability-web-ui-and-dashboard.md).

### Verify ingestion and live fleet status with `curl`

Confirm the server is healthy (`GET /v1/health` is unauthenticated) and verify active/idle agent heartbeats on `GET /v1/fleet/agents`:

```bash
curl -sf http://127.0.0.1:8080/v1/health | jq .

curl -sf \
  -H "Authorization: Bearer ${FABRICA_TELEMETRY_INGEST_TOKEN}" \
  "http://127.0.0.1:8080/v1/fleet/agents" | jq .
```

Fleet's `outstanding_escalation_count` and optional `escalation` refer to work escalated by that agent in that repository, not necessarily its current task. An `unknown` state means evidence is insufficient; it does not count as outstanding. See [work-level escalations](../crates/fabrica-telemetry/README.md#work-level-escalations) for selection and live update rules.

To inspect all confirmed handoffs, including PR-only work, use Fleet read access with `GET /v1/fleet/escalations?repo=octo/demo&agent=a%5Bbot%5D`. Supply the exact repository and triggering login. Pass `next_cursor` back as `cursor` with the same scope for subsequent pages. `total` covers all outstanding work; `issue_count` counts only items with an original issue number. Neither count uses the Issues page's time window or filters.

Once agents are shipping events, you can also query `/v1/agents`, `/v1/agents/{agent}/activity`, `/v1/issues`, `/v1/issues/{n}/timeline`, `/v1/kpis/summary`, `/v1/locks/health`, and stream live updates over `GET /v1/stream/events` (with additional analytical and SSE query capabilities tracked under #118, #120, #121, #162, and #163).

### Active throughput

Use [Factory Metrics trends](../webapp/README.md#factory-metrics-trends) at `/kpis?window=30d&bucket=day&rolling=7d` or the read-authenticated `GET /v1/kpis/active-throughput?window=30d&bucket=day&rolling=7d` to compare output with measured execution. This [ADR 0032](./adrs/0032-delivery-efficiency-analytics.md) series appears alongside `/v1/kpis/throughput`, which counts lifecycle merges per elapsed unit with inclusive bounds and its existing fallbacks.

* **Merges:** Count a feature delivery PR once per repository. Use the verified merge CI identity or GitHub PR snapshot for `merged_at`, never runner, close or update time. `unverified_merge_time` counts undated candidates across the selected repositories and author, outside the buckets. An exact runner match on PR, SHA and actor, the delivery owner's App bot or GitHub's merge queue establishes automation. A verified non-agent user counts as human. Missing or unresolved actors, including unrelated bots, remain `unknown_merger`. A handoff or escalation alone decides neither result.
* **Activity:** Count recorded delivery execution when performed, including unsuccessful attempts, open work and peer reviews. Clip stage execution, Copilot calls and local checks to the interval and merge boundary. Exclude Stage 7, remote CI, queues, human waits, polling and idle time. Union overlapping milliseconds per agent across selected repositories, sum across agents and divide by 3,600,000. Author and reviewer hours can overlap. Two autonomous merges and one human merge over 90 and 30 active minutes yield one autonomous PR per active agent-hour.
* **Coverage:** Use the summary or rolling point directly, never an average of bucket rates. Zero autonomous merges over measured positive hours yields zero. Zero hours, missing execution boundaries (including orphaned invocations) or GitHub-only deliveries without runner history withhold the ratio. Known hours remain visible. These are observed samples, not evidence of complete telemetry during outages.

Omit `repo` for all repositories or pass one `owner/name`. `agent` is a contribution view, not a ranking: it selects authored merges and that agent's activity, including reviews. Only `feature_delivery` is supported. Model filters return `400` because overlapping work has no unique model-hour.

Use `window=24h|7d|30d|90d` (default `7d`) or RFC 3339 `[from,to)` bounds, up to 90 days. UTC `bucket=hour|day|week|month` defaults to day. Weeks start Monday and months start on the first. `is_partial` marks clipped edges. `rolling=7d|30d` uses exact trailing days at each bucket end, returning null until the complete interval fits inside the read. More than 366 buckets returns `400`. If `truncated` is true, the 10,000-row budget was exceeded and totals are withheld. Narrow the scope.

For drill-down, repeat the returned `from`, `to` and `revision` with the same filters and `samples=merges|activity|exclusions`. Use `sample_from` and `sample_to` for a bucket or rolling point. Activity contributors show clipped intervals before union, in Unix milliseconds. A null start denotes a missing interval. Follow `next_cursor` with `cursor` (25 rows by default, `limit` up to 100). Changed evidence or a mismatched cursor returns `400`; refresh the series.

### Post-merge quality

Use read-authenticated `GET /v1/kpis/quality?repo=sample/widget&window=30d&bucket=day&rolling=7d`.
The API reads stored evidence only. It makes no GitHub calls and does not use CI duration baselines.
Each `feature_delivery` PR counts once per repository, including human-reconciled deliveries.
Use the original GitHub merge time, not the report, repair or reversal date. Later observations and corrections update that original bucket.

For each signal, `per_100` is `100 * affected / measured`. **Do not add the rates.** A single delivery can contribute to all three:

* `ci_failure`: A [red default-branch revision](#default-branch-ci-evidence) in the first 24 hours counts once across jobs and reruns, even after recovery (`ci_recovered`). `ci_new`, `ci_inherited` and `ci_origin_unknown` split red revisions by exact first-parent comparison. A shared incident can turn multiple revisions red without establishing new defects. A SHA shared by multiple PRs (`ci_shared_sha`) cannot establish a measured CI outcome.
* `confirmed_regression`: At least one standing [maintainer-confirmed incident](#maintainer-confirmed-regressions) within seven elapsed days. Duplicate reports count once. Withdrawals can revise an old result. A covered negative means no recorded confirmation, not proof of no defect.
* `seven_day_revert`: At least one [verified reversal](#seven-day-default-branch-reversals) landed within seven elapsed days, even across a bucket or query boundary. Reapplication does not erase the hit.

Each horizon is `[merge, merge + duration)`. The response's `as_of` applies to the whole snapshot.
`sample_size` counts dated merges. `unverified_merge_time` counts undated candidates separately, never in a bucket.
For each signal, `pending` includes immature merges, with `pending_hits` shown separately. `eligible` counts mature merges.
`measured` excludes `unknown` (missing or ambiguous), `stale` (watermark short of the deadline) and `incomplete` (such as a failed refresh).
`coverage` is the measured fraction of the full sample, null without candidates. `partial` flags unmeasured candidates.
No measured merges means a null rate, not zero. For example, 20 measured merges with two red revisions, one confirmed regression and one timely reversal yield 10, 5 and 5 per 100. Five more three-day-old merges can inform CI but not the seven-day rates.

Omit `repo` for all repositories. `agent` selects the original owner and `model` selects the first linked implementation invocation, including work before the window. Unknown attribution remains visible in unfiltered counts.
Use `window=24h|7d|30d|90d` (default `7d`) or explicit RFC 3339 `[from,to)` bounds up to 90 days. For mature seven-day rates, select a window ending at least seven days ago.
UTC `bucket=hour|day|week|month` defaults to day. Weeks start Monday and calendar months on the first. `is_partial` marks clipped edges. More than 366 buckets returns `400`.
The summary and `rolling=7d|30d` points use counts, never averages of bucket rates. Rolling points are null until a complete trailing interval fits. Above 10,000 candidates `truncated` applies to the entire read and totals, buckets and contributors are withheld. Narrow the scope.

To inspect a bucket or rolling point, repeat the returned `from`, `to`, `revision` and filters with that point's `sample_from` and `sample_to`. Pair `signal=ci_failure|confirmed_regression|seven_day_revert` with `samples=affected|measured|exclusions` to narrow the page without changing totals.
Contributors include repository, PR, unambiguous issue number, source watermarks and representative run/job, confirmation comment and reversal references. Follow `next_cursor` as `cursor` (default 25, maximum `limit=100`). Changed evidence, maturity or mismatched scope returns `400`; refresh the series.

### Verify runner revisions in Fleet

Check the **Build SHA** for each repository and agent, not just its package version or heartbeat. `GET /v1/fleet/agents` and `fleet.updated` expose `revision.build_sha` from the running binary's `fabrica version --json` metadata. A short SHA matches the corresponding prefix of the full commit. Neither the working checkout nor `--update-baseline-sha` identifies the binary.

In `auto` mode (`--exit-on-main-update`), `revision.observation` records the last successful update fetch's `default_branch_sha` and `observed_at`. This is the **update repository**, which can differ from the work repository. Checks run at startup when a baseline is needed and at safe cycle boundaries, never on a heartbeat or in the middle of a stage. Failed fetches do not refresh the timestamp.

In `pinned` mode, including `tools/run-agent --no-pull`, automatic updates are off. Verify the intended build and deploy manually. For automatic updates, use `revision_status`:

* `unknown`: Older runners, missing build metadata or missing/expired observations cannot establish the current revision. Wait for a safe boundary, then check the deployed binary and update fetch logs.
* `mismatch`: The build differs, but there is not yet enough evidence for a warning. Wait for another check.
* `pending`: The runner explicitly selected an update restart. Let it drain, then verify the supervisor replaces it after exit `75`.
* `stale`: Two fresh mismatches at least one polling interval apart, excluding planned restarts. Check the supervisor, selected branch, update baseline and build logs. Rebuild and restart at a safe boundary.
* `current`: Fresh evidence matches the build. Verify this after rollout even if the package version did not change.

Each observation expires after `max(3 × polling.interval_seconds, 300)` seconds. `revision_valid_until` bounds the reported classification. Long work alone never proves staleness. The separate `status` field reports heartbeat liveness, not revision freshness.

## 7. Observability dashboard and telemetry API

`fabrica-telemetry-api` embeds the compiled read-only Observability Web UI (`webapp/dist/`) in a single minimal non-root container image (`deploy/Dockerfile.telemetry`) with no Node.js runtime, shell helpers, or write GitHub credentials ([ADR 0008](./adrs/0008-observability-web-ui-and-dashboard.md) and [ADR 0009](./adrs/0009-webapp-implementation-architecture.md)). Run `--no-ui` or set `FABRICA_TELEMETRY_UI_ENABLED=false` when you need a headless API-only instance.

### Start the local Compose observability profile

Default `docker compose up -d` starts only the stateless agent pool. To enable the SQLite telemetry database and web dashboard alongside your pool:

1. Add telemetry shipping settings to your untracked mode-`0600` `deploy/.env`:

   ```bash
   FABRICA_TELEMETRY_API_URL=http://telemetry-api:8080
   FABRICA_TELEMETRY_INGEST_TOKEN=<output-of-openssl-rand-hex-32>
   # Optional: override the local loopback port (defaults to 8080)
   # FABRICA_TELEMETRY_PORT=8080
   ```

2. Build locally (if not pulling a release image) and start the pool with the `observability` profile:

   ```bash
   docker build -f deploy/Dockerfile.telemetry -t ghcr.io/timfpark/fabrica-telemetry-api:v0.1.0 .
   docker compose --env-file deploy/.env -f deploy/compose.example.yml --profile observability up -d
   ```

3. Open the read-only dashboard in your browser at `http://127.0.0.1:8080`. Container health is monitored automatically via the built-in exec-form probe (`fabrica-telemetry-api healthcheck` against `http://127.0.0.1:8080/v1/health`).

### Loopback-only Compose authentication boundary

In `deploy/compose.example.yml`, `telemetry-api` binds `0.0.0.0:8080` inside the private container network with `--allow-insecure-no-auth`, while publishing the port **exclusively** to host loopback (`127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}:8080`):

* **Read-only UI, `/v1/*` queries, and dashboard SSE topics** are accessible from the local host without browser token headers when `FABRICA_TELEMETRY_READ_TOKEN` is unset. The private `wakeups` topic is unavailable in that configuration.
* **`/v1/ingest/*` write ingestion** still enforces `Authorization: Bearer ${FABRICA_TELEMETRY_INGEST_TOKEN}` whenever `FABRICA_TELEMETRY_INGEST_TOKEN` is set (there is no implicit fallback from `FABRICA_TELEMETRY_READ_TOKEN` to `FABRICA_TELEMETRY_INGEST_TOKEN` in this mode).
* Agent containers ship events over the private `fabrica_telemetry` internal bridge network (`http://telemetry-api:8080`), while `telemetry-api` uses the mounted read-only `fabrica_ro_app_key` secret (mode `0400`) for GitHub timeline reconciliation.
* **Never** bind `telemetry-api` to a public interface or remove the `127.0.0.1:` host publish prefix while `--allow-insecure-no-auth` is enabled.

### Private repository wakeups

Polling remains the default. The [ADR 0024](./adrs/0024-github-app-webhooks.md) stream requires no GitHub provisioning or `fabrica onboard` changes. Subscribing does not enable webhook ingress. Keep SSE private and connect to the API process that publishes the hints; sharing a database does not share live notifications.

To verify access, request `GET /v1/stream/events?topics=wakeups&repo=acme%2Fdemo` over a trusted HTTPS connection with the explicitly configured `FABRICA_TELEMETRY_READ_TOKEN` in the `Authorization: Bearer` header. Use a separate secret from the ingest token. **The read credential covers the entire API's read surface**; the repository filter is not authorization. Only grant it to clients trusted for all repositories.

Expect `200 text/event-stream` and a `stream.heartbeat` every 15 seconds by default. Missing or incorrect credentials, an ingest-only configuration and anonymous loopback access return `401`, even with `--allow-insecure-no-auth`. Use exactly one `owner/name`, no `agent` and no other topics; invalid filters return `400`. Omitted or empty `topics` still select only the dashboard topics.

A live `github.wakeup` frame contains `v: 1`, `repo`, `kind` (`discovery` or `ci`) and optional `issue`, `pr` and `head_sha`. Hints have no SSE `id` or history. After lag or reconnect, check GitHub for current state; never treat a hint as approval or evidence that CI passed.

For new or existing runners, enable [idle discovery](./cli.md#idle-discovery-wakeups) and [watched-head CI wakeups](./cli.md#watched-head-ci-wakeups) at launch only. With an idle test runner, verify that a matching live event causes fresh GitHub discovery before the normal interval. During a Stage 5b watch, verify that a matching `ci` event prompts an early PR and CI read, an old SHA does not, and polling continues if the stream disconnects. Restart without `--wakeup-url` to return to polling alone.

### SQLite persistence, backup, and retention

The `telemetry_data` named volume mounts at `/var/lib/fabrica` (owned by UID `10001` user `fabrica`) and stores `/var/lib/fabrica/telemetry.db` in SQLite WAL mode (`telemetry.db`, `telemetry.db-wal`, `telemetry.db-shm`).

* **Consistent online backups:** Avoid copying raw `.db` files directly while writers are active without including WAL state. Take a point-in-time snapshot using SQLite's online backup API (or pause `telemetry-api` briefly before archiving the volume):

  ```bash
  # Option A: Stop telemetry-api briefly and archive the Compose project-scoped volume
  # (Compose prefixes named volumes with the project name: `deploy` by default for
  # `-f deploy/compose.example.yml`, or the value of `-p` / `COMPOSE_PROJECT_NAME`.)
  docker compose --env-file deploy/.env -f deploy/compose.example.yml stop telemetry-api
  docker run --rm \
    -v "${COMPOSE_PROJECT_NAME:-deploy}_telemetry_data:/data:ro" \
    -v "$PWD/backups:/backup" \
    ubuntu:24.04 tar czf "/backup/fabrica-telemetry-$(date -u +%Y%m%dT%H%M%SZ).tar.gz" -C /data .
  docker compose --env-file deploy/.env -f deploy/compose.example.yml --profile observability up -d telemetry-api
  ```

* **Retention and scaling:** For single-host pools, periodic volume snapshots and host disk monitoring are sufficient. For multi-host pools or long-term retention, point `FABRICA_TELEMETRY_DATABASE_URL` at PostgreSQL 16+ (`postgres://...`) per [ADR 0007](./adrs/0007-telemetry-database-state-ledger-and-outbox.md) and run `fabrica-telemetry-api --migrate-only` before rolling out upgrades.

### Reverse-proxy deployment for shared dashboards

For shared team access outside `127.0.0.1`, remove `--allow-insecure-no-auth`, configure distinct `FABRICA_TELEMETRY_INGEST_TOKEN` and `FABRICA_TELEMETRY_READ_TOKEN` secrets on `fabrica-telemetry-api`, and place an authenticating reverse proxy (TLS + SSO/OIDC/Basic auth) in front of the loopback port:

* **Server-side read-token injection only:** Browser `EventSource` cannot send custom `Authorization` headers. Inject `Authorization: Bearer <FABRICA_TELEMETRY_READ_TOKEN>` at the reverse proxy after authenticating the operator. Never pass `FABRICA_TELEMETRY_READ_TOKEN` in URL query strings or store tokens in browser `localStorage`/`sessionStorage`.
* **Block `/v1/ingest/*` externally:** Deny all external requests to `/v1/ingest/*` at the reverse proxy so only agent containers on the private network can ingest events using `FABRICA_TELEMETRY_INGEST_TOKEN`.
* **Disable proxy buffering for SSE:** Disable response buffering and extend read timeouts on `/v1/stream/events` so `text/event-stream` frames and 15-second keep-alive heartbeats flush immediately.

#### Reference Nginx configuration

```nginx
server {
    listen 443 ssl http2;
    server_name fabrica.example.com;

    # Authenticate operators here (OIDC / auth_request / client TLS) before proxying.

    # Deny external ingestion traffic; agents reach /v1/ingest/* only over the private network.
    location ^~ /v1/ingest/ {
        return 403;
    }

    # Unbuffered Server-Sent Events stream with server-side read token injection.
    location = /v1/stream/events {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host $host;
        proxy_set_header Authorization "Bearer ${FABRICA_TELEMETRY_READ_TOKEN}";
        proxy_buffering off;
        proxy_cache off;
        proxy_read_timeout 1h;
        add_header X-Accel-Buffering no;
    }

    # Read-only UI and /v1/* query endpoints with server-side read token injection.
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header Authorization "Bearer ${FABRICA_TELEMETRY_READ_TOKEN}";
    }
}
```

#### Reference Caddy configuration

```caddyfile
fabrica.example.com {
    # Authenticate operators here (for example forward_auth to an OIDC proxy).

    # Deny external ingestion traffic; agents reach /v1/ingest/* only over the private network.
    @ingest path /v1/ingest/*
    respond @ingest 403

    # Unbuffered SSE stream with server-side read token injection.
    @sse path /v1/stream/events
    reverse_proxy @sse 127.0.0.1:8080 {
        flush_interval -1
        header_up Authorization "Bearer {$FABRICA_TELEMETRY_READ_TOKEN}"
    }

    # Read-only UI and /v1/* query endpoints with server-side read token injection.
    reverse_proxy 127.0.0.1:8080 {
        header_up Authorization "Bearer {$FABRICA_TELEMETRY_READ_TOKEN}"
    }
}
```

## 8. Stage 6 human merge gate and human recovery

The runner merges directly and refreshes PR branches locally. No new repository setting is required. If `merge_policy` fails, check the [supported merge settings](./cli.md#merge-delivery-commit-strategy-and-branch-updates) before restarting the pool. Changing commit strategy does not enable GitHub auto-merge or Merge Queue.

* **Outstanding issues:** Choose **Issues > Escalation > Outstanding** or open `/issues?escalation=outstanding`. This shows confirmed outstanding issues once each, even after an agent stops or switches work. Without an explicit status, this view searches all statuses instead of defaulting to Merged. Widen the time window for older work. The read API accepts the same filter at `GET /v1/issues?escalation=outstanding`. Resolved, unconfirmed and PR-only escalations do not appear in this list.
* **Finding an escalation:** Use the `repo` and `diagnostic_comment` on the original `escalation.triggered` event, not the agent's current assignment. Open `https://github.com/<repo>/issues/<target_number>#issuecomment-<comment_id>` for `target_kind: issue` or use `/pull/` instead of `/issues/` for `pr`. For older events or missing comment IDs, use the event's `pr_number` or `issue_number` and timestamp to locate the discussion.
* **Stage 3 branch recovery:** `remote_branch_exists` stops implementation before local checks. For `remote_branch_lookup_failed`, restore access to origin and verify the branch state before retrying. After a push, `check_run_publish_failed` and `pr_create_failed` leave the branch intact. Before clearing `needs-human`, inspect the branch at the reported SHA and check for an existing PR. If no PR exists, open one linking the issue when appropriate, or remove the branch only after confirming it is disposable.
* **Uncertain PR creation:** GitHub can create a PR even if its response is lost. Stage 3 does not replay the request. Only an explicit Draft plan rejection permits one Ready attempt. On a creation error, including a duplicate-PR `422`, the runner reads open PRs for the pushed branch without using cached results. It resumes normal publication only if exactly one PR exists and the live PR matches the repository on both sides, branch, pushed SHA, default base, agent author and unique closing issue. A branch name alone is insufficient. Missing, conflicting or unreadable evidence triggers `pr_create_failed`. Check the issue comment for both the creation error and the verification failure.
* **Before peer review:** The author checks the live head before initial review and re-review. If GitHub reports a conflict or required base update, the foreground author handles feedback and Stage 5c sync without waiting for approval or blocked CI. A live review claim or `needs-human` hold stops repair. Peers discard a review if the head becomes conflicting during review. Unknown mergeability gets at most three two-second rechecks before release; a clean base advance alone does not require a push.
* **Merge readiness:** Every push, including a clean sync, needs fresh CI and `review.required_approvals` distinct non-author approvals on the new head. A preserved GitHub `APPROVED` decision does not count. Missing approvals restore `needs-review`. Missing, pending or failing external checks return to CI, even with `review.wait_for_ci: false`. Stage 6 rechecks GitHub immediately before merge, including enabled Commit Statuses but excluding `fabrica/*` Check Runs. Post-review conflicts and base races use the same `limits.max_sync_attempts` budget as early repairs. Exhaustion escalates to `needs-human`.
* **Human merge gate:** A `merge.require_human_paths` match anywhere in the Git diff (including either side of a rename) or `require-human-merge` on the PR or linked issue requires human approval. Without it, the runner posts a readiness summary, sets `needs-human` on both, assigns the human owner, sets Backlog `Outcome` to `Ready for human merge: PR #<pr>`, and cleans up the worktree.
* **Returning a handoff to automation:** A non-author human outside the agent pool with current `write`, `maintain` or `admin` permission must approve the exact head. That approval must remain their latest decisive review. Then release the PR hold as described below. Workflow changes and GitHub rejections for missing workflow permission still require manual merge.
* **Resuming after `needs-human`:** The latest removal of `needs-human` from the PR by a non-author human outside the pool with current `write`, `maintain` or `admin` permission starts a new retry window for feedback, CI fixes, syncs and review failures ([ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md)).
* **Triaging Stage 7 follow-ups:** A clean merge normally produces no follow-ups. The runner files [evidence-backed proposals](./adrs/0002-issue-agent-lifecycle.md#stage-7-follow-up-discovery-and-cleanup) with `needs-triage` and assigns the resolved human owner. Remove `needs-triage` and add a Backlog row when ready for autonomous execution.

### Inspecting Stage 7 follow-ups

In **Factory Metrics > Quality, Cost & CI Health > Stage 7 follow-ups**, select the same repository and agent scope for both windows.
After all runners in scope have picked up the discovery policy and open-work deduplication changes, use **Custom**.
Set **From** to an RFC 3339 timestamp after rollout and any in-flight checks under the old policy.
Set **To** after about 49 subsequent ordinary Backlog deliveries, then select **Apply**. Save the URL to keep those bounds fixed.

Compare with December 17 at 18:00 through December 18 at 06:44 Pacific, 2026: 49 completions, 66 filings (1.35 per completion) and 9 measured zero-proposal results (18.4% of completions).
Record proposal and filing totals, both measured sample sizes, rates, zero count and share, skipped or failed checks and unknowns.
If coverage differs, report it alongside the comparison: the dashboard rates use measured samples, not all completions. The baseline is not a target.
Open several completed parents in **Issues > Issue Summary** and follow their Stage 7 links. Check whether each filing describes a consequential, distinct problem rather than a duplicate or minor cleanup.
Use normal deliveries only. Do not replay earlier merges or automatically triage the filings.

With telemetry enabled, read `followups` on `GET /v1/issues/13/timeline?repo=example-org/example-repo`.
`discovery_outcome` is `measured`, `skipped_or_failed` or `unknown`. Check `proposed` against `filed`, `filing_outcome` and `issue_numbers`.
For example, two proposals and one successful create give `proposed: 2`, `filed: 1` and `filing_outcome: partial`. A `null` count means missing evidence, not zero.

For a delivery cohort, read `followups` on `GET /v1/kpis/summary` with optional `repo`, `agent`, `from` and `to`.
The inclusive bounds select completion events, not merges or subsequent triage activity. Each `feature_delivery` parent counts once per repository in the window, regardless of PR or child count.
The runner completing the issue supplies the author. A reconciled close alone counts as unknown, never as a measurement, and needs a known lifecycle owner to appear in an agent slice.

* `mean_proposed` and `zero_proposal_fraction` divide `total_proposed` and `zero_proposals` by `measured_discoveries`. Compare `skipped_or_failed` and `unknown_discoveries` with `completions` to check coverage.
* `mean_filed` divides `total_filed` by `measured_filings`. This includes known legacy counts and counts only successful writes, even for partial or failed filing. It excludes skipped discovery.
* A measured zero contributes to the sample. Means and fractions are `null` without samples. Two measured parents with zero and two proposals and zero and one filings give means of 1 and 0.5 and a zero-proposal fraction of 0.5.

Filter the runner's stderr NDJSON for one parent and PR. The same [completion fields](./adrs/0003-stage-prompts-contracts-observability.md#stage-7-follow-up-counts) travel with optional telemetry. No collector or replay is needed.

```bash
jq 'select(.event == "issue.completed" and .repo == "example-org/example-repo"
    and .issue_number == 13 and .pr_number == 101)
    | {repo, issue_number, pr_number, issue_trace_id, outcome, followup_proposals,
       followup_filing_outcome, followup_issues_filed, followup_issue_numbers}' runner.ndjson
```

For ordinary Backlog deliveries, measure the share with `followup_proposals == 0` among those with a numeric count. Count only verified distinct proposals after deduplication, before issue creation. Empty and fully covered results are measured zeros. Exclude `completed_followup_skipped` (`null`) and older records without a count. Zero filings alone cannot tell you how many proposals there were.

Compare proposals with `followup_issues_filed` and the child numbers in `followup_issue_numbers`. For `followup_filing_outcome: partial` or `failed`, inspect `followup.failed` on the same `issue_trace_id`. Do not replay sessions or file test issues.

### Checking Stage 7 discovery

No onboarding changes, new permissions or settings are needed. After merge the
runner uses its existing Issues and Pull requests access to list open work,
including drafts, held, prioritized and `needs-triage` items. It skips the
Backlog Issue and completed pair. The lookup allows 15 seconds and three
uncached pages of 100 items, without retries. The existing read-only session
gets every number and title. The runner adjusts the per-body cap from 512
down to 128 UTF-8 bytes to fit the space left after merge evidence, marking
omissions and skipping discovery if the complete index still cannot fit.
It may use up to five targeted read-only views to clarify plausible matches
if read access is provisioned. It compares triggers, causes and fixes, not
keywords. Only `open_work_check: distinct` permits filing.

On the next normal delivery, compare `followup.discovery` counts and redacted
summary with `gh issue list --state open --limit 300` and
`gh pr list --state open --limit 300` in the repository. Check
`issue.completed.followup_issue_numbers` against the new `needs-triage` issues.
The snapshot is not a lock against simultaneous filings. Measure overlap among
new filings on subsequent deliveries, tracking skipped comparisons separately;
do not replay merges or bulk-edit old tickets.

For `followup.failed` with `open_work_unavailable`, check access, pagination and
`gh api rate_limit`. For `open_work_incomplete`, compare the reported bytes with
`prompts.budgets.total_prompt_bytes`: the index never displaces merge evidence.
Both skip discovery without posting a comment. For `open_work_unverified`,
inspect the cited work manually; independently verified proposals can still
be filed. A skipped discovery emits `issue.completed` with
`outcome: completed_followup_skipped`, not a successful no-match result.

### Releasing a paired hold

1. Resolve the escalation and check both timelines for independent pauses. A non-author human outside the pool with current `write`, `maintain` or `admin` access removes `needs-human` **on the PR**. Do not remove `require-human-merge` or dismiss reviews to resume work.
2. On the next foreground poll, the author checks the PR's **Paired `needs-human`** comment against the head and both label events. Look for `issue.paired_hold` with `action: released` and verify that only the matching issue label disappeared. Assignments stay intact. CI, review and merge requirements still apply.
3. For `action: held` or `not_recorded`, inspect `reason`, the current head and closing link, the last label changes on both timelines and the remover's current access. Restore failed API access and let the author poll again. If the PR removal was unauthorized, have an authorized operator review both holds; absence of a PR label is not proof of consent.
4. Older escalations, partial writes, changed heads or links, duplicate receipts and new issue holds may have no provable match. Leave independent or uncertain pauses in place. After confirming the issue hold itself is resolved with its owner, an authorized human can clear that issue label manually. Do not manufacture a receipt or toggle the PR label to force a match.

[Paired release](./adrs/0030-paired-hold-release.md) is automatic for new eligible escalations. It needs no new scopes, labels, settings or onboarding. Upgrade the pool together; the author must trust the escalating peer via `agents.trusted_logins`.

### Repairing a stale human handoff

With direct merges and the Issue backlog, the foreground author checks one held PR per minute at most, rotating across PRs. No new permissions, labels or provisioning are needed. Verify `pr.handoff_check` in the runner log. A confirmed conflict or required update changes the unowned row to `Human merge blocked: PR #N needs base sync` and posts **Human merge blocked** on the PR once for that head and hold. An unknown result, a clean base advance or an unverifiable pair is not a conflict.

1. Check both timelines, the closing issue, the reported head and the current base. **Do not approve a conflicting head.** Leave independent pauses and `needs-clarification` intact. For a manual-only workflow handoff, coordinate repair and manual merge with the owner; there is no paired release.
2. To authorize normal convergence including Stage 5c, a non-author human outside the pool with current write, maintain or admin access removes only `needs-human` on the PR. Follow [paired release](#releasing-a-paired-hold) if the issue stays held. Never dismiss reviews or remove `require-human-merge`.
3. Check the sync result and local checks, then wait for fresh CI and peer review. The author restores readiness only after verifying recovery. Review and approve the **new SHA** before releasing a new handoff for merge. CODEOWNERS and manual gates still apply. See [ADR 0038](./adrs/0038-stale-human-handoffs.md).

## 9. Two-agent bootstrap verification

### Automated full Stages 1–7 verification suite

Rehearse reconciliation on Unix without a live pool. The paused-clock
[busy-author test](../crates/fabrica-runner/tests/support/reconciliation.rs) compares
actual synthetic GitHub calls with sweep totals during 1,800 seconds of foreground work.
It checks off, observe, enabled, `--once`, missing external CI, lost Ready responses,
heartbeat continuity and shutdown. The agent tests inject contention, stale evidence,
holds, throttling, worker failure, restart, rollback and update exits.

```bash
cargo test --locked -p fabrica-runner --test agent_mvp --test peer_review_convergence -- busy_author_rehearsal stage5c_
cargo test --locked -p fabrica-agent --lib -- runner::tests::observation hung_observation runner_lease
```

Fabrica includes an automated end-to-end two-agent verification suite in [peer_review_convergence.rs](../crates/fabrica-runner/tests/peer_review_convergence.rs) exercising two decoupled `IssueAgentRunner` instances (`agent-author` and `agent-peer`) over a real bare Git `origin`, isolated clones, real worktrees, deterministic `checks.local_command`, `refs/fabrica/locks/backlog`, and NDJSON redacting telemetry:

```bash
cargo test -p fabrica-runner --test peer_review_convergence -- --nocapture
```

This verifies:

1. **Full Stages 1–7 happy path:** Backlog claim -> readiness -> implementation + local gate -> PR open -> `REQUEST_CHANGES` -> Stage 5a feedback and any known Stage 5c sync -> fresh CI and `APPROVE` -> Stage 6 merge, linked issue close, Backlog row removal, dependent `Prerequisite` unblocking (preserving malformed rows) -> Stage 7 read-only `followup` discovery filing `needs-triage` issues -> worktree and local branch cleanup. A conflict known before re-review takes two reviews in total. A required update arriving only after approval takes a third.
2. **Stage 6 human reserved-path & label merge gate:** PRs touching `.fabrica/**` or `.github/workflows/**` (or carrying `require-human-merge`) halt before merge, label both PR and issue `needs-human`, set Backlog `Outcome` to `Ready for human merge: PR #<pr>`, emit `pr.handoff_human_merge`, and leave zero orphaned worktrees.
3. **Stage 7 validation-failure recovery:** Terminal malformed Stage 7 output logs an error, posts a brief note on the closed issue, skips creating follow-up issues, emits `issue.completed`, and unconditionally cleans up local worktrees and branches.

### Live two-agent smoke test against a GitHub repository

To verify two live Issue Agents against a real GitHub repository:

1. Complete [repository onboarding](#1-repository-onboarding-fabrica-init), including active default-branch protection.
2. [Configure the machine-user pool](#configure-a-machine-user-pool) with both logins (`adam` and `betty`). Verify each identity reports one trusted peer using separate clones (`clone-adam` and `clone-betty`) and distinct `GH_TOKEN` values:

   ```bash
   GH_TOKEN="$ADAM_GH_TOKEN" fabrica doctor --log-format pretty
   GH_TOKEN="$BETTY_GH_TOKEN" fabrica doctor --log-format pretty
   ```

3. Queue two test issues in the central Backlog Issue: issue `#A` (`Prerequisite: None`) and dependent issue `#B` (`Prerequisite: #A`).
4. Run `adam` (`fabrica run --once`) to claim `#A`, pass readiness, implement, pass `checks.local_command`, and open PR `#P`. If GitHub reports a conflict, run `adam` again to sync before review.
5. Wait for CI on the resulting head. Run `adam` again to promote a queued Draft if needed. Once `#P` is Ready with `needs-review`, run `betty` (`fabrica run --once`) to claim it in Stage 1 Tier 2 and submit a `commit_id`-pinned Stage 4 peer review.
6. Run `adam` (`fabrica run --once`) to complete Stage 5 convergence, Stage 6 merge + Backlog completion (confirming `#A` is removed and `#B`'s `Prerequisite` is updated to `None`), and Stage 7 follow-up discovery + worktree/branch cleanup.
7. Optionally queue a second issue touching `.fabrica/config.yml` or labeled `require-human-merge` to observe the Stage 6 human merge gate stopping cleanly before `gh pr merge`.
