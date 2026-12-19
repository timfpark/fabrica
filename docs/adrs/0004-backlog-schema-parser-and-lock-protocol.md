---
title: "ADR 0004: Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol"
description: Defines the canonical central Backlog Issue markdown table schema, tolerant parser and surgical row patch invariants, prerequisite resolution semantics, Git-ref lease lock edge cases, and concurrent human edit reconciliation
author: Tim Park
ms.date: 2026-12-11
ms.topic: concept
subsystems:
  - backlog
  - agent
keywords:
  - adr
  - backlog
  - markdown schema
  - parser
  - git-ref lock
  - concurrency
  - prerequisites
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-10); amended 2026-12-11 to transition unowned dependent rows' `Outcome` from `Blocked on prerequisites` to `Ready for implementation` when Stage 6 clears their last prerequisite; amended 2026-12-11 by [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (Phase 2 Backlog conflict reconciliation); amended 2026-12-12 to apply bounded Stage 1 completion reconciliation to `CLOSED` (`COMPLETED` or `null`) backlog rows under `refs/fabrica/locks/backlog`; amended 2026-12-13 to enforce atomic check-and-claim preconditions (`Owner`, live issue eligibility, and repo-wide CONWIP cap) and `Owner` fencing on `Release`/`UpdateOutcome` inside `refs/fabrica/locks/backlog`; amended 2026-12-12 by [ADR 0011](./0011-automated-issue-decomposition.md) (adds shared `insert_row`, `replace_row`, and `update_prerequisites` surgical Backlog mutation primitives, `decompose` / `groom` lock purposes, pre-write duplicate/cycle invariants, and semantic post-write verification predicates); amended 2026-12-13 by [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (generalizes named Git-ref locks for `refs/fabrica/locks/security_review` with per-lock TTL clamping, non-force CAS lease renewal, and the `security_review` lock purpose); amended 2026-12-14 by [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) (extends `PrerequisiteResolver` with `backlog.dependency_source` (`merged` | `table` | `native`), cross-repo fail-closed `blocked_by` evaluation, hybrid cycle detection, Stage 6 unblocking refinement under native dependencies, and backend-agnostic `BacklogPort` contracts); amended 2026-12-17 by [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (Option A runner leases); amended 2026-12-18 by [ADR 0031](./0031-backlog-grooming.md) (guarded prerequisite additions and `reorder_rows`); amended 2026-12-18 by [ADR 0035](./0035-subsystem-aware-backlog-selection.md); amended 2026-12-19 by [ADR 0037](./0037-repository-provisioning.md) (starter table source only); amended 2026-12-19 by [ADR 0038](./0038-stale-human-handoffs.md).
* Subsystems: `backlog`, `agent`
* The central Backlog Issue body may contain arbitrary human prose, headings, and non-backlog tables around a single authoritative GFM pipe table with six required columns (`#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, `Prerequisite`). Optional `<!-- fabrica:backlog:start -->` and `<!-- fabrica:backlog:end -->` delimiters disambiguate the active table when needed; zero or multiple matching tables without delimiters fail fast with a schema error rather than guessing.
* The parser tolerates human web-UI whitespace, unaligned pipes, CRLF/LF line endings, extra human-maintained columns, and GFM backslash-escaped pipes (`\|`). During Stage 1 reads, malformed rows are skipped with a `backlog.row_malformed` warning and preserved verbatim; targeted writes to a malformed or duplicated row fail safe without mutating the issue. Surgical row patches operate at the line and cell level so surrounding prose, table headers, untouched rows, and formatting remain byte-for-byte identical.
* Prerequisites accept `None` (or tolerated empty sentinels) or comma-separated local issue references (`#2, #3`). Stage 1 Tier 3 evaluates live GitHub issue state for every referenced prerequisite, treating only `CLOSED` (`COMPLETED` or legacy `null`) issues as satisfied while keeping rows with `OPEN`, `CLOSED (NOT_PLANNED)`, `CLOSED (DUPLICATE)`, missing, non-issue, unparseable, or cyclic prerequisites ineligible with a `backlog.prerequisite_anomaly` warning. Stage 6 (and bounded Stage 1 closed-row reconciliation for human-merged or manually closed `COMPLETED`/`null` issues, emitting `backlog.reconciled`) removes the completed row, strips `#<n>` from remaining valid rows' `Prerequisite` cells (replacing the final item with `None`), and transitions `Outcome` from `Blocked on prerequisites` to `Ready for implementation` on unowned rows whose last prerequisite was cleared while leaving other columns and non-matching outcomes unchanged.
* `refs/fabrica/locks/backlog` uses orphan commits reusing the default branch tree with a structured `key: value` metadata body (`schema_version`, `lock_ref`, `lock_id`, `holder`, `run_id`, `purpose`, `acquired_at`, `expires_at`, `ttl_seconds`). Stale-lock expiry is evaluated exclusively against GitHub's server clock (the lock commit's server-assigned `committer.date` plus `ttl_seconds` and `clock_skew_grace_seconds` compared against the API response `Date` header) to eliminate inter-agent clock skew, combined with equal-jitter exponential backoff, pre-write ownership and remaining-TTL fencing, and SHA-checked release.
* Option A reuses that server clock, grace period and SHA checks for `RunnerLease` at `refs/fabrica/locks/runner/<sanitized-agent>-<fnv1a32>`. Its separate TTL defaults to 180 seconds. Non-force CAS renewal defaults to 60 seconds and must run strictly before half the effective TTL. Backlog lock bounds and purposes do not change.
* Post-write verification re-reads the Backlog Issue after a short settle delay using semantic per-action predicates (rather than full-body byte equality) so unrelated human edits survive intact. If a concurrent human UI save overwrote the agent's mutation, the runner re-checks mutation preconditions against the new body, re-applies the surgical patch at most once (`locks.max_verify_retries`, default `1`) when still valid, or aborts cleanly if a human superseded the row.

## Context

[ADR 0001](./0001-monorepo-structure.md) and [ADR 0002](./0002-issue-agent-lifecycle.md) place the prioritized work queue in a pinned central GitHub Backlog Issue that humans edit directly in the GitHub web UI and Issue Agents update under an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`). [ADR 0003](./0003-stage-prompts-contracts-observability.md) defines the structured NDJSON telemetry events (`lock.acquired`, `lock.contention`, `lock.released`, `backlog.updated`) emitted around those operations.

Before implementing the backlog parser, surgical row patcher, and Git-ref lease client in Issue #9, five operational boundaries must be specified unambiguously:

* Humans edit the central Backlog Issue manually in the GitHub web UI, introducing unaligned columns, extra prose, auxiliary tables, non-standard empty markers, or occasional row typos. The parser must tolerate normal human edits without corrupting the document or misinterpreting ambiguous rows as claimable.
* Surgical patches must modify only the targeted row cells (or dependent `Prerequisite` and newly unblocked `Outcome` cells on completion) so diffs stay minimal and human notes remain untouched.
* Multi-issue prerequisites, manually closed or cancelled (`NOT_PLANNED`) issues, typoed issue numbers, and accidental dependency cycles must resolve deterministically so agents neither deadlock nor build on rejected foundations.
* Distributed lock acquisition over GitHub's Git Data REST API must handle container clock skew, stale-lock takeover races, contention backoff, lease exhaustion, and safe release without deleting another agent's live lock.
* Because humans editing the Backlog Issue in the GitHub web UI do not acquire `refs/fabrica/locks/backlog`, post-write verification must distinguish a harmless concurrent edit to another row from an overwritten mutation and reconcile safely without clobbering human intent.

## Decisions

### 1. Canonical Backlog Issue markdown schema

#### Document structure and table discovery

A central Backlog Issue is a UTF-8 Markdown document that may include arbitrary introductory prose, headings, HTML comments, checklists, and auxiliary reference tables alongside the prioritized backlog table.

Table discovery executes in four deterministic steps:

1. Ignore all lines inside fenced code blocks (` ``` ` or `~~~` per CommonMark/GFM rules) and multi-line HTML comments so illustrative examples in prose are never mistaken for live backlog rows.
2. Check for explicit table boundary comments on standalone lines (ignoring leading/trailing horizontal whitespace): `<!-- fabrica:backlog:start -->` and `<!-- fabrica:backlog:end -->`.
   * If both markers appear exactly once in valid order, restrict table discovery strictly to the slice between them.
   * If only one marker appears, the order is inverted, or multiple marker pairs appear, fail fast with `backlog.schema_error`.
3. Scan the active slice top-to-bottom for GFM pipe tables whose header row contains all six required canonical columns (matched case-insensitively after trimming surrounding whitespace), followed immediately by a valid GFM delimiter row.
4. Enforce strict cardinality:
   * Exactly **one** matching table MUST be found.
   * If **zero** matching tables exist, fail fast with `backlog.schema_error` (never synthesize or overwrite the issue body).
   * If **more than one** table matches the six required column headers (for example, a human added an archive table using identical column names without boundary markers), fail fast with `backlog.schema_error` rather than guessing which table is active. Auxiliary tables with different header sets (such as a status legend) are ignored and preserved verbatim.

An empty backlog table (header row plus separator row with zero data rows) is valid.

#### Column contract

`fabrica onboard` and `fabrica init` use the same [starter Backlog Issue body](../../crates/fabrica-core/src/init.rs). Its canonical header, shown in [ADR 0001](./0001-monorepo-structure.md) and [ADR 0002](./0002-issue-agent-lifecycle.md), is:

```markdown
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 ADR: Backlog Issue markdown schema, parser tolerance rules, and lock-lease edge cases | `backlog`, `agent` | `@adam` | PR #25 awaiting checks/review | None |
| 9 | #9 Implement Backlog Issue parser, surgical row patcher, and `refs/fabrica/locks/backlog` lease client | `backlog`, `agent` | | Blocked on prerequisites | #4, #8 |
```

Column rules:

* Required columns: `#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, and `Prerequisite` (readers also accept plural `Prerequisites` as a case-insensitive alias for `Prerequisite`; writers never rewrite the header row).
* Column indexing: the parser maps columns by header name rather than hardcoded positions, tolerating reordered columns and preserving any additional human-maintained columns (such as `Target` or `Notes`) untouched during surgical patches.
* Duplicate or missing required column headers fail fast with `backlog.schema_error`.
* The separator row immediately beneath the header must contain one delimiter cell per header column, each matching `^:?-{1,}:?$` after trimming whitespace.

#### Cell formats and ownership

| Column         | Owned by      | Canonical writer format                          | Tolerated reader forms                                                                  | Validation / invariants                                                                                            |
|----------------|---------------|--------------------------------------------------|-----------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------|
| `#`            | Human         | Positive integer (`4`, `84`)                     | `<n>` or `#<n>` after trimming                                                          | Must be a positive base-10 integer `>= 1`; unique across the table                                                 |
| `Work item`    | Human         | `#<n> <Title>`                                   | Arbitrary single-line Markdown text or link (`[#<n> Title](...)`)                       | Preserved verbatim; if leading `#<m>` is present, `m` must equal `#` column value                                  |
| `Subsystems`   | Human         | Comma-separated backticked tags (`` `a`, `b` ``) | Backticked or plain comma-separated tags, empty, `None`, or `-`                         | Preserved verbatim; tags trimmed and stripped of optional backticks on read                                        |
| `Owner`        | Human / Agent | Empty cell or `` `@<login>` ``                   | Empty, `` `@<login>` ``, `@<login>`, or `<login>`                                       | Valid GitHub login (`[A-Za-z0-9-]`, max 39 chars, optional `[bot]`); any non-empty cell blocks claims              |
| `Outcome`      | Human / Agent | Single-line status text                          | Arbitrary single-line Markdown text or empty                                            | Writers collapse newlines to spaces, escape pipe characters as `\|`, and cap agent-written strings at 200 chars    |
| `Prerequisite` | Human / Agent | `None` or comma-space list (`#2, #3`)            | Empty, `None`, `-`, `—`, `N/A` (empty); `,`/`;`/space-separated `#<n>`, `<n>`, or links | Cross-repo refs or unrecognized text make the row malformed/ineligible (never treated as unblocked)                |

Writing `` `@<login>` `` in `Owner` (matching [ADR 0001](./0001-monorepo-structure.md) and [ADR 0002](./0002-issue-agent-lifecycle.md)) avoids triggering spurious GitHub `@`-mention notifications on backlog edits while remaining immediately scannable. Readers normalize logins case-insensitively per GitHub username semantics.

Standard `Outcome` values written by Issue Agents across lifecycle stages:

| Lifecycle transition                          | `Owner` mutation     | `Outcome` mutation                                                          |
|-----------------------------------------------|----------------------|-----------------------------------------------------------------------------|
| Stage 1 Tier 3 issue claim                    | Set `` `@<agent>` `` | Set `In progress`                                                           |
| Stage 2 `needs_clarification`                 | Clear (empty)        | Set `Needs clarification`                                                   |
| Stage 2 `already_resolved`                    | Clear (empty)        | Set `Appears already resolved`                                              |
| Stage 2 `too_complex`                         | Clear (empty)        | Set `Too complex; needs decomposition`                                      |
| Stage 3 PR opened                             | Unchanged            | Set `PR #<pr> awaiting checks/review`                                       |
| Stage 3–5 Human Escalation                    | Clear (empty)        | Set `Needs human`                                                           |
| Stage 6 reserved-path / `require-human-merge` | Clear (empty)        | Set `Ready for human merge: PR #<pr>`                                       |
| Stage 6 PR merged and issue closed            | Remove row           | Remove row; update dependent `Prerequisite`s and unblock unowned `Outcome`s |

Stage 1 eligibility NEVER parses `Outcome` prose; eligibility is governed exclusively by `Owner`, `Prerequisite`, and live GitHub issue state.

### 2. Parser tolerance and surgical patch invariants

#### Whitespace, escaping, and line-ending tolerance

* Line endings: detect the document's line ending (`\r\n` if present on the header line, otherwise `\n`) and preserve it verbatim on write.
* Row framing: canonical rows have leading and trailing pipes (`| ... |`), matching `.markdownlint.json` `MD055`. Readers also tolerate leading/trailing horizontal whitespace around rows and GFM rows omitting outer pipes.
* Column padding and alignment: readers trim leading and trailing horizontal whitespace around each cell value regardless of column width or pipe alignment. Writers NEVER re-pad or re-align untouched rows.
* Escaped pipes: per GFM table specification (Section 4.10), row tokenization treats backslash-escaped pipes (`\|`) as literal cell content rather than column separators (including inside inline code spans, where GFM also requires `\|` escaping) and unescapes `\|` to `|` when reading cell values.
* Table termination: the table ends at the first blank line, non-table line (no unescaped pipe), or EOF after the separator row. Trailing blank lines and text after the table remain untouched.

#### Malformed and manually edited row handling

The parser distinguishes recoverable **row-level** defects from fatal **table-level** schema errors so a single human typo in a lower-priority row never halts the entire agent pool:

| Failure class | Concrete examples                                                                                                                                               | Behavior during Stage 1 read scan                                                                          | Behavior during targeted write (`claim`, `outcome`, `release`, `complete`)                                            |
|---------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------|
| Row-level     | Wrong cell count; non-integer `#`; `#` disagrees with leading `#<m>` in `Work item`; duplicate `#` rows; invalid `Owner` token; unparseable `Prerequisite` text | Log `backlog.row_malformed` (`warn`), skip row (ineligible to claim), preserve row verbatim on other edits | Fail safe: abort write without editing Backlog Issue, release lock, log error, escalate active issue to `needs-human` |
| Table-level   | Zero backlog tables; multiple ambiguous backlog tables; missing/duplicate required header; broken separator row; mismatched boundary comments                   | Log `backlog.schema_error` (`error`), skip Tier 3 claiming for this poll cycle                             | Fail safe: abort write without editing Backlog Issue, release lock, escalate active issue to `needs-human`            |

Two additional row-level rules prevent subtle errors:

* Duplicate issue numbers: if issue `#<n>` appears in two or more rows, mark ALL rows carrying `#<n>` as malformed (`reason_code: "duplicate_issue_number"`) so agents neither claim a duplicate nor guess which row to patch.
* CONWIP accounting: during Stage 1 Tier 3 CONWIP checks (`limits.max_active_backlog_items`), any data row (valid or otherwise) whose `Owner` column is parseable and non-empty counts toward active occupied backlog items so malformed claims never bypass the repo-wide cap.
* Idempotent removal on Stage 6 completion: if a human already deleted row `#<n>` manually before Stage 6 runs, Stage 6 treats row removal as already satisfied, still strips `#<n>` from any remaining valid rows' `Prerequisite` cells, and completes cleanly.

#### Surgical row patch invariants

The patcher operates directly on raw line and cell character offsets rather than deserializing and re-rendering the entire Markdown document:

1. Byte-for-byte preservation outside modified rows: every line before the table, the header line, the separator line, every untouched data row (including malformed untouched rows and custom column alignment), and every line after the table MUST be identical byte-for-byte before and after patching.
2. Cell-level rewriting on modified rows:
   * When updating `Owner` and/or `Outcome` on row `#<n>`, preserve `#`, `Work item`, `Subsystems`, `Prerequisite`, and any extra human columns byte-for-byte. Rewrite only the targeted cell slices using single-space padding (` <value> ` for non-empty cells; a single space ` ` between pipes, yielding `| |`, for an empty cell).
   * When updating `Prerequisite` on a dependent row in Stage 6, preserve every other cell on that row byte-for-byte and rewrite only the `Prerequisite` cell slice—except when clearing the last prerequisite on an unowned row whose trimmed `Outcome` matches `Blocked on prerequisites` (case-insensitive), in which case rewrite `Outcome` to `Ready for implementation` as well.
   * When removing a completed row in Stage 6, delete only that single line and its line terminator, preserving surrounding rows and blank lines.
   * If a targeted row originally omitted outer pipes, wrap the rewritten row with leading and trailing pipes while keeping untouched cells intact.
3. Pre-write invariant self-check: before sending `gh issue edit`, the patcher re-parses the candidate output in memory and verifies that:
   * Table boundaries, header row, separator row, and all prose outside the table are byte-for-byte unchanged.
   * Only the intended row(s) changed (or the single target row was removed and only rows previously listing `#<n>` had their `Prerequisite` cell—and, when newly unblocked while unowned with `Outcome` `Blocked on prerequisites`, their `Outcome` cell—rewritten).
   * No new `backlog.schema_error` or newly introduced `backlog.row_malformed` errors appear on modified rows.
   * If this self-check fails, abort the write immediately without modifying GitHub and release the lock.

### 3. Prerequisite resolution semantics

#### Parsing rules

A `Prerequisite` cell is parsed after trimming surrounding whitespace:

* Empty sentinels: empty string, `None`, `-`, `—`, or `N/A` (case-insensitive) parse to an empty list `[]`.
* Multi-prerequisite lists: split on commas `,`, semicolons `;`, or runs of whitespace (ignoring empty tokens produced by trailing commas such as `#4,`).
* Accepted item tokens:
  * `#<n>` where `<n>` is a positive base-10 integer (`^[1-9][0-9]*$`)
  * Bare `<n>` matching `^[1-9][0-9]*$`
  * Markdown link `[#<n>](<url>)` or `[<n>](<url>)` whose target URL points to an issue in the same repository (or a relative/same-repo issue URL matching `/issues/<n>`).
* Rejected tokens: cross-repository references (`owner/other#12`), arbitrary prose (`Waiting on design review`, `TBD`), negative numbers, or zero (`#0`). If ANY token in a non-sentinel cell is rejected, the entire row's prerequisite list is marked unparseable (`backlog.row_malformed`), and the row is treated as **blocked / ineligible** (never treated as having zero prerequisites).
* Deduplication: repeated references to the same issue number within one cell (for example `#4, #4`) are deduplicated while preserving first-seen order.

#### Stage 1 evaluation and anomaly handling

Before scanning rows for Stage 1 Tier 3 eligibility, the runner builds a directed dependency graph across all parsed backlog rows and executes cycle detection (three-color DFS):

* Any row participating in a cycle (including a self-reference `#10 -> #10` or mutual cycle `#10 -> #11 -> #10`) or transitively depending on a cycle is marked ineligible for claiming and emits `backlog.prerequisite_anomaly` (`reason_code: "cyclic_prerequisite"`, including `cycle_path`).

For each remaining unclaimed row whose `Prerequisite` list is non-empty, the runner resolves each referenced issue `#P` against live GitHub issue state via `gh` (memoized per poll cycle so shared prerequisites like `#13` are queried at most once per poll):

| Live GitHub state of `#P`         | `stateReason`           | Satisfied? | Runner action                                                                                                  |
|-----------------------------------|-------------------------|------------|----------------------------------------------------------------------------------------------------------------|
| `CLOSED` (issue, not PR)          | `COMPLETED` or `null`   | **Yes**    | Satisfied even if `#P` was closed manually outside Stage 6 and still appears in the cell                       |
| `OPEN` (issue)                    | Any                     | **No**     | Normal blocked state; skip row and continue scanning                                                           |
| `CLOSED` (issue)                  | `NOT_PLANNED`           | **No**     | Emit `backlog.prerequisite_anomaly` (`closed_not_planned`); skip row until a human updates or removes `#P`     |
| `CLOSED` (issue)                  | `DUPLICATE`             | **No**     | Emit `backlog.prerequisite_anomaly` (`closed_duplicate`); skip row until a human repoints or removes `#P`      |
| Missing / deleted (`404` / `410`) | n/a                     | **No**     | Emit `backlog.prerequisite_anomaly` (`missing_issue`); skip row (never assume a typoed number is satisfied)    |
| Pull request (not an issue)       | n/a                     | **No**     | Emit `backlog.prerequisite_anomaly` (`not_an_issue`); skip row                                                 |

Stage 1 Tier 3 stays strictly read-only on blocked or anomalous rows (it does not comment on or relabel unowned issues during polls), avoiding multi-agent comment races and poll spam while surfacing anomalies cleanly through structured logs.

#### Stage 6 removal and prerequisite rewriting

When Stage 6 merges a PR and confirms issue `#<n>` is closed (`COMPLETED`), the runner applies the following transformation inside a single `refs/fabrica/locks/backlog` lock hold:

1. Remove the row for `#<n>` if still present in the table.
2. For every remaining **valid** row whose parsed `Prerequisite` list contains `#<n>`:
   * Remove all occurrences of `#<n>` while preserving the original relative order of remaining prerequisites.
   * If one or more prerequisites remain, rewrite the `Prerequisite` cell as `#<p1>, #<p2>, ...` (comma-space separated) and leave `Outcome` unchanged.
   * If zero prerequisites remain, rewrite the `Prerequisite` cell as `None`. If the row also has an empty `Owner` and its trimmed `Outcome` matches `Blocked on prerequisites` (case-insensitive), update `Outcome` to `Ready for implementation`; otherwise leave `Outcome` unchanged.
   * Leave the dependent row's `Owner` and all other columns byte-for-byte unchanged.
3. Leave any malformed rows untouched and log `backlog.row_malformed` so Stage 6 never corrupts manually edited rows.

Example before and after Stage 6 completes issue `#4`:

```markdown
<!-- Before -->
| 4 | #4 ADR: Backlog schema and lock protocol | `backlog`, `agent` | `@adam` | PR #25 awaiting checks/review | None |
| 3 | #3 ADR: Outer runner runtime | `repo`, `agent` | | Blocked on prerequisites | #4 |
| 9 | #9 Implement backlog parser and lock client | `backlog`, `agent` | | Blocked on prerequisites | #4, #8 |

<!-- After -->
| 3 | #3 ADR: Outer runner runtime | `repo`, `agent` | | Ready for implementation | None |
| 9 | #9 Implement backlog parser and lock client | `backlog`, `agent` | | Blocked on prerequisites | #8 |
```

### 4. Git-ref lock (`refs/fabrica/locks/backlog`) protocol edge cases

#### Ref namespace and lightweight orphan lock commit

The lock lives at `refs/fabrica/locks/backlog`. Keeping lock refs under `refs/fabrica/locks/*` avoids cluttering `refs/heads/*` or `refs/tags/*`, avoids triggering branch-push CI workflows, and stays outside branch protection rules on `main`.

Manual and scripted edits use the same lease via [`fabrica backlog lock`](../cli.md#fabrica-backlog-lock) (`./tools/cli backlog lock` from source). The operator must re-read under lock, patch surgically, verify ownership and remaining TTL immediately before saving, verify the result by re-reading and release only the matching SHA. `exec` manages the lease, not the edit.

To prepare an acquisition attempt without requiring a local Git worktree or pushing objects:

1. Resolve the default branch's current tree SHA via `gh api repos/{owner}/{repo}/commits/{default_branch}` (`commit.tree.sha`, cached briefly or refreshed per lock acquisition).
2. Create a lightweight orphan commit via `POST /repos/{owner}/{repo}/git/commits` with:
   * `tree`: the resolved default-branch tree SHA (zero new blobs or trees uploaded)
   * `parents`: `[]` (orphan commit so old lock commits form no history chain and remain collectable once the ref is deleted)
   * `message`: the canonical lock commit message below
   * Omit `author` and `committer` fields so GitHub stamps `committer.date` authoritatively with GitHub's own UTC server clock.

Create a fresh lock commit for each acquisition attempt (after any backoff sleep) so the server-stamped `committer.date` reflects when acquisition actually occurs rather than when contention began.

#### Canonical lock commit message schema

Every lock commit message uses a fixed subject line, one blank line, and strict `key: value` lines (UTF-8, LF line endings):

```text
fabrica:lock refs/fabrica/locks/backlog

schema_version: 1
lock_ref: refs/fabrica/locks/backlog
lock_id: 7b4e1c2a-9f30-4d8e-a1b2-3c4d5e6f7a8b
holder: adam
run_id: 8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c
purpose: claim
issue_number: 42
acquired_at: 2026-12-10T18:30:00Z
expires_at: 2026-12-10T18:31:00Z
ttl_seconds: 60
```

Field definitions:

* Subject line: `fabrica:lock refs/fabrica/locks/backlog`.
* `schema_version` (required): integer `1`.
* `lock_ref` (required): `refs/fabrica/locks/backlog`.
* `lock_id` (required): per-acquisition UUID v4 (emitted in [ADR 0003](./0003-stage-prompts-contracts-observability.md) `lock.acquired` and `lock.released` events).
* `holder` (required): GitHub login of the acquiring agent (emitted as `holder` in `lock.contention`).
* `run_id` (required): runner startup UUID matching [ADR 0003](./0003-stage-prompts-contracts-observability.md).
* `purpose` (required): `claim`, `outcome`, `release`, `complete`, `decompose`, or `groom`.
* `issue_number` (optional): positive integer target issue number when applicable.
* `acquired_at` (required): UTC RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`) for human auditability.
* `expires_at` (required): UTC RFC 3339 timestamp (`acquired_at + ttl_seconds`) for human auditability.
* `ttl_seconds` (required): positive integer matching `locks.backlog_ttl_seconds` (default `60`).

#### Clock-skew tolerance and authoritative server time

Client hosts and containers can drift from wall-clock UTC. Relying on client-computed `expires_at` against another client's local clock risks premature lock theft (if the holder's clock lags) or prolonged deadlocks after crashes (if the holder's clock runs fast).

Therefore, expiry calculations use **GitHub's server clock exclusively**:

1. Record `server_now` from the HTTP `Date` response header of the `GET` call inspecting the existing lock ref or commit (falling back to local UTC only if the header is absent).
2. Read `committer.date` from the lock commit object (stamped by GitHub when `POST /git/commits` created the commit).
3. Parse `ttl_seconds` from the commit message, clamping it to `[10, max(locks.backlog_ttl_seconds * 2, 300)]` (and falling back to `locks.backlog_ttl_seconds` with a warning if the commit message is malformed so a manually created or corrupted lock ref cannot deadlock the pool).
4. Treat the lock as **expired** if and only if:

   ```text
   server_now > committer.date + effective_ttl_seconds + locks.clock_skew_grace_seconds
   ```

The `locks.clock_skew_grace_seconds` buffer (default `5` seconds) absorbs 1-second HTTP `Date` truncation, minor GitHub fleet clock variance, and in-flight API latency without relying on client clock synchronization.

#### Acquisition, contention backoff, stale-lock takeover, and fencing

Every lock acquisition executes inside a bounded loop up to `locks.max_acquire_attempts` (default `5`):

1. **Atomic create**: call `POST /repos/{owner}/{repo}/git/refs` with `{"ref": "refs/fabrica/locks/backlog", "sha": "<my_lock_sha>"}`.
   * HTTP `201 Created`: lock acquired! Record `acquired_server_time` (from `my_lock_commit.committer.date`), emit `lock.acquired`, and enter the critical section.
   * HTTP `422 Unprocessable Entity`: lock already exists -> proceed to step 2.
   * HTTP `429` or `5xx` or network error: apply rate-limit (`Retry-After` / `X-RateLimit-Reset`) or transient backoff without counting as lock contention (subject to an outer request retry cap).
2. **Inspect holder and expiry**:
   * Call `GET /repos/{owner}/{repo}/git/ref/fabrica/locks/backlog` (capturing `server_now` from the HTTP `Date` header). If HTTP `404`, the previous holder just released the lock; loop immediately to retry acquisition.
   * Fetch `GET /repos/{owner}/{repo}/git/commits/{existing_sha}`, extract `committer.date` and metadata, and evaluate expiry against `server_now`.
   * Emit `lock.contention` (`lock_ref`, `holder`, `attempt`, `backoff_ms`, `expired`).
3. **Unexpired lock -> equal-jitter exponential backoff**:
   * For failed attempt `k` in `1 .. (locks.max_acquire_attempts - 1)`:

     ```text
     cap_ms     = min(locks.max_backoff_ms, locks.initial_backoff_ms * 2^(k - 1))
     backoff_ms = random_int(floor(cap_ms / 2), cap_ms)
     ```

   * Equal jitter guarantees a minimum pause of `cap_ms / 2` (avoiding immediate retry collisions) while spreading contending agents uniformly across `[cap_ms / 2, cap_ms]`. With defaults (`initial_backoff_ms: 500`, `max_backoff_ms: 8000`, `max_acquire_attempts: 5`), retries span roughly 3.75 to 7.5 seconds total.
4. **Expired lock -> race-mitigated stale-lock cleanup**:
   * GitHub's REST `DELETE /git/refs/...` endpoint does not accept an `expected_sha` precondition. If two agents detect the same expired lock `S_old` simultaneously, an unguarded delayed `DELETE` from the slower agent could accidentally remove the faster agent's newly acquired lock.
   * To minimize and contain this race:
     1. Sleep a short randomized jitter (`[100, 500] ms`) to desynchronize peers observing the same expiry boundary.
     2. Re-read `GET /repos/{owner}/{repo}/git/ref/fabrica/locks/backlog` and confirm `object.sha == S_old`. If the ref is gone (`404`) or now points to a different SHA, another agent already replaced it; do **not** call `DELETE`—continue the acquisition loop.
     3. Call `DELETE /repos/{owner}/{repo}/git/refs/fabrica/locks/backlog` (treating `404`/`422` as benign) and emit `lock.stale_deleted` (`lock_ref`, `stale_lock_id`, `stale_holder`, `stale_sha`, `expired_by_seconds`).
     4. Create a fresh lock commit and attempt atomic `POST /repos/{owner}/{repo}/git/refs`.
5. **In-lock atomic preconditions and pre-write ownership/TTL fencing**:
   * Keep the critical section minimal: perform non-backlog GitHub operations (PR creation, PR merge, escalation labeling/assignment) **before** acquiring the lock.
   * **Escalation ordering invariant**: whenever an agent releases a Backlog Issue row due to readiness bounce or human escalation (`needs-clarification`, `needs-human`, or Stage 6 human merge handoff), it MUST apply the blocking label and human assignee on the individual issue **before** acquiring `refs/fabrica/locks/backlog` to clear `Owner`. Clearing `Owner` first would expose a race window where a peer bot claims the row before the blocking label is visible.
   * Inside the critical section, immediately after reading the fresh Backlog Issue body:
     * For **`claim`**:
       1. Verify row `#<n>` exists, is well-formed, and has `Owner` either empty or equal to `@<agent>` (case-insensitive). If another owner holds the row, abort without mutating `#<backlog>` (`AbortedAlreadyClaimed`). Note: `Outcome` prose is never parsed to gate eligibility (Section 1); an unowned row with `Outcome: Needs clarification` remains claimable once humans clear the blocking label/assignee on `#<n>`.
       2. Enforce the repo-wide CONWIP cap (`limits.max_active_backlog_items`): count distinct owned active rows in the freshly fetched Backlog Issue body plus any open PR-backed active items not already counted in the table (`active_owned_rows + extra_pr_only_count`). If the row is not already owned by `@<agent>` and the total is `>= max_active_backlog_items`, abort without mutating `#<backlog>` (`AbortedConwipCapReached`).
       3. Re-fetch individual issue `#<n>` uncached (`GET /repos/{owner}/{repo}/issues/{n}`) and verify it is still `OPEN`, has no blocking labels (`needs-triage`, `needs-human`, `needs-clarification`, `blocked`), and satisfies actor-aware assignee rules (zero assignees for `[bot]` actors; sole assignee `@<agent>` for non-bot user actors). If ineligible, abort without mutating `#<backlog>` (`AbortedIneligible`).
       4. On any `claim` abort (`AbortedAlreadyClaimed`, `AbortedConwipCapReached`, `AbortedIneligible`), roll back `DELETE /issues/{n}/assignees` only for non-bot user accounts (skipped for `[bot]` actors), release the lock cleanly, emit `work.claim_lost`, and do not escalate.
     * For **`release`** and **`outcome`**: enforce `Owner` fencing — if row `#<n>`'s parsed `Owner` is not `@<agent>` (case-insensitive), including when it is empty, emit `backlog.not_owned` (`warn`) and abort without mutating `#<backlog>` (`AbortedNotOwned`).
   * Immediately after computing the surgical patch—and right before issuing `gh issue edit`—re-read `GET /repos/{owner}/{repo}/git/ref/fabrica/locks/backlog` (capturing `server_now`) and verify BOTH:
     * `object.sha == <my_lock_sha>` (ownership has not been lost to a delayed stale delete or expiry takeover), AND
     * `server_now <= my_committer_date + ttl_seconds - locks.min_remaining_ttl_seconds` (sufficient lease margin remains, default `10` seconds, so the process was not stalled by OS pause or network hangs).
   * If either fencing check fails, emit `lock.ownership_lost` (`phase: "pre_write"`), **abort the Backlog Issue write**, release safely if still owned, and restart acquisition if attempts remain.
6. **Safe SHA-checked release**:
   * Always execute release in a `finally` / cleanup block on every exit path from the critical section.
   * Fetch `GET /repos/{owner}/{repo}/git/ref/fabrica/locks/backlog`:
     * If `object.sha == <my_lock_sha>`, call `DELETE /repos/{owner}/{repo}/git/refs/fabrica/locks/backlog` (ignoring `404`/`422`) and emit `lock.released` with `verified: true` and `hold_ms`.
     * If `404` or `object.sha != <my_lock_sha>`, do **not** call `DELETE` (avoiding deleting another agent's lock); emit `lock.ownership_lost` (`phase: "release"`) and `lock.released` with `verified: false` and `hold_ms`.

#### Behavior when acquisition attempts are exhausted

When `locks.max_acquire_attempts` is exhausted, emit `lock.acquire_exhausted` (`lock_ref`, `attempts`, `total_wait_ms`, `action`) and apply stage-appropriate recovery:

| Stage / action                                  | Exhaustion recovery                                                                                                                                |
|-------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------|
| Stage 1 Tier 3 (`claim`)                        | Roll back individual issue claim (`gh issue edit <n> --remove-assignee @me`), do not escalate to `needs-human`, return to Stage 1 for next poll    |
| Stage 3 PR opened (`outcome`)                   | Log warning and proceed; `Owner` is already recorded and the PR is open and linked to the issue                                                    |
| Stage 2 / 3–5 release or escalation (`release`) | Post a brief note on the individual issue noting that the Backlog Issue `Owner` cell could not be cleared due to lock contention; continue cleanup |
| Stage 6 completion (`complete`)                 | Wait 10 seconds and run one final acquisition cycle; if still exhausted, post a note on the closed issue and proceed unconditionally to Stage 7    |

### 5. Concurrent human UI edit reconciliation

Humans editing the central Backlog Issue in the GitHub web UI do not acquire `refs/fabrica/locks/backlog`. A human who opened the editor before the agent's write and clicked "Update comment" afterward will overwrite the issue body with their browser snapshot (last-write-wins).

#### Semantic post-write verification

After `gh issue edit <backlog> --body` returns success, while still holding `refs/fabrica/locks/backlog`:

1. Wait `locks.verify_delay_ms` (default `250` ms) and re-fetch the Backlog Issue body directly without conditional `If-None-Match` caching.
2. Parse the returned body and evaluate the **semantic verification predicate** for the attempted action (rather than checking full-body byte equality, so a human edit to an unrelated row or prose saved after our write is preserved rather than clobbered):

| Action     | Semantic verification predicate                                                                                                                                                                         |
|------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `claim`    | Row `#<n>` exists, parsed `Owner` equals `@<agent>` (case-insensitive), and `Outcome` matches the expected written string                                                                               |
| `outcome`  | Row `#<n>` exists, parsed `Owner` equals `@<agent>`, and `Outcome` matches the expected written string                                                                                                  |
| `release`  | Row `#<n>` is absent (human removed it) OR exists with empty `Owner` and `Outcome` matching the expected written string                                                                                 |
| `complete` | Row `#<n>` is absent from the table, no remaining valid row lists `#<n>` in its parsed `Prerequisite` list, and no newly unblocked unowned dependent row still has `Outcome` `Blocked on prerequisites` |

If the predicate passes, verification succeeds and the runner proceeds directly to safe lock release.

#### Precondition re-check and bounded conflict retry

If the semantic predicate fails (indicating a concurrent human edit overwrote our mutation or the table was structurally altered):

1. Check retry budget (`locks.max_verify_retries`, default `1`). If already exhausted, emit `backlog.verification_failed`, release the lock safely, and apply the stage fallback rules below.
2. Verify that the newly fetched body still parses cleanly (no `backlog.schema_error`) and re-check our lock ownership and remaining TTL (`>= locks.min_remaining_ttl_seconds`). If lease time is insufficient or ownership was lost, release safely and re-acquire a fresh lock before retrying.
3. Re-evaluate **action preconditions** against the newly fetched body so the agent never overrides an explicit human decision or breaches concurrency invariants:
   * `claim`: abort without retrying (`backlog.conflict_aborted`, `reason_code: "human_superseded"` or `"conwip_cap_reached"`) if row `#<n>` was deleted, assigned to a different non-empty `Owner`, became malformed, gained new unsatisfied prerequisites, or if the fresh body now breaches the repo-wide CONWIP cap (`max_active_backlog_items`). If row `#<n>` is still present, unclaimed, within CONWIP, and eligible (our `Owner` write was simply overwritten by an unrelated human edit), re-apply the surgical patch onto the fresh body.
   * `outcome`: abort (`human_superseded`) if row `#<n>` was deleted, malformed, or reassigned to another `Owner`; otherwise re-apply onto the fresh body.
   * `release`: abort (`human_superseded`) if row `#<n>` was reassigned to another `Owner` or became malformed; if still showing `@<agent>` as `Owner`, re-apply clear + `Outcome` onto the fresh body.
   * `complete`: re-apply removal of `#<n>` (if reintroduced), strip `#<n>` from all remaining valid rows' `Prerequisite` cells, and transition newly unblocked unowned rows' `Outcome` from `Blocked on prerequisites` to `Ready for implementation` on the fresh body (preserving any newly added human rows). Because `complete` cannot distinguish a stale browser snapshot from an intentional revert during the short `locks.verify_delay_ms` window—and `Outcome` prose does not govern Stage 1 eligibility—a revert of a newly unblocked unowned row back to `Blocked on prerequisites` with no prerequisites during that window is overridden on retry (matching how reintroduced prerequisites are re-stripped), while any other `Outcome` value, non-empty `Owner`, or newly added prerequisite is preserved.
4. Emit `backlog.conflict_retrying`, submit the re-patched body via `gh issue edit`, wait `locks.verify_delay_ms`, and re-run semantic verification.
5. Terminal fallback if verification still fails or was aborted:
   * Stage 1 Tier 3 (`claim`): unassign `@me` from individual issue `#<n>`, release lock, and return to Stage 1 without escalating.
   * Stages 2, 3, 5 (`outcome`, `release`): if aborted because a human superseded ownership, respect the human edit and log `backlog.conflict_aborted`; if verification failed due to sustained concurrent edits, post a concise diagnostic note on issue `#<n>` so a human can reconcile the backlog row, release the lock, and continue.
   * Stage 6 (`complete`): post a concise note on the closed issue noting that backlog row cleanup encountered sustained concurrent edits, release the lock, and proceed unconditionally to Stage 7 cleanup.

### 6. Observability events and `.fabrica/config.yml` extensions

#### Structured log events

In addition to `lock.acquired`, `lock.contention`, `lock.released`, and `backlog.updated` established in [ADR 0003](./0003-stage-prompts-contracts-observability.md), the backlog parser and lock client emit the following NDJSON events:

| Event name                     | Level   | Required event-specific fields                                                                                               |
|--------------------------------|---------|------------------------------------------------------------------------------------------------------------------------------|
| `backlog.schema_error`         | `error` | `backlog_issue`, `reason_code`, `details`                                                                                    |
| `backlog.row_malformed`        | `warn`  | `backlog_issue`, `row_index`, `raw_issue`, `reason_code`                                                                     |
| `backlog.prerequisite_anomaly` | `warn`  | `backlog_issue`, `issue_number`, `prerequisite_ref`, `reason_code`, `cycle_path` (when cyclic)                               |
| `backlog.conflict_retrying`    | `warn`  | `backlog_issue`, `action`, `issue_number`, `attempt`, `reapplied_unblocked_issues` (when re-applying outcomes on `complete`) |
| `backlog.conflict_aborted`     | `warn`  | `backlog_issue`, `action`, `issue_number`, `reason_code`                                                                     |
| `backlog.not_owned`            | `warn`  | `backlog_issue`, `action` (`release`, `outcome`), `issue_number`, `expected_owner`, `current_owner`                          |
| `backlog.verification_failed`  | `error` | `backlog_issue`, `action`, `issue_number`, `retries_attempted`                                                               |
| `lock.stale_deleted`           | `warn`  | `lock_ref`, `stale_lock_id`, `stale_holder`, `stale_sha`, `expired_by_seconds`                                               |
| `lock.ownership_lost`          | `warn`  | `lock_ref`, `lock_id`, `expected_sha`, `observed_sha`, `phase` (`pre_write`, `release`)                                      |
| `lock.acquire_exhausted`       | `warn`  | `lock_ref`, `attempts`, `total_wait_ms`, `action`                                                                            |

#### Optional `.fabrica/config.yml` (`version: 1`) additions

All new tuning parameters are optional extensions under `locks` with built-in defaults:

```yaml
# Optional extensions to .fabrica/config.yml (version: 1)
locks:
  backlog_ttl_seconds: 60       # Established in ADR 0002
  max_acquire_attempts: 5       # Established in ADR 0002
  initial_backoff_ms: 500       # Equal-jitter exponential backoff base delay
  max_backoff_ms: 8000          # Maximum backoff sleep between acquisition attempts
  clock_skew_grace_seconds: 5   # Server-clock grace buffer before deleting an expired lock
  min_remaining_ttl_seconds: 10 # Minimum remaining lease time required before editing Backlog Issue
  verify_delay_ms: 250          # Read-after-write settle delay before post-write verification GET
  max_verify_retries: 1         # Maximum reconciliation retries when post-write verification fails
```

## Alternatives considered

### Full AST table re-serialization and column re-alignment on every edit

Parsing the Backlog Issue into a full Markdown AST and re-rendering the entire table with aligned columns would guarantee uniform formatting after every agent write. We rejected this approach because re-padding untouched rows produces noisy full-table diffs in GitHub's edit history, increases conflict surface against human edits, and risks rewriting manually formatted or slightly malformed rows that the agent had no reason to touch.

### Using `git push --force-with-lease` instead of `gh api` for lock refs

Managing `refs/fabrica/locks/backlog` over the Git wire protocol (`git push --force-with-lease=refs/fabrica/locks/backlog:<expected_sha>`) provides native server-side compare-and-swap on both stale-lock replacement and lock release, eliminating the narrow stale-delete race window inherent in GitHub's REST `DELETE /git/refs`. We rejected Git wire pushes for `version: 1` to stay consistent with [ADR 0002](./0002-issue-agent-lifecycle.md) (`gh api`-only locking), avoid requiring a local Git clone or Git remote credential helper during read-only Stages 1 and 2, and keep all repository mutations routed cleanly through `gh`. Jittered pre-delete SHA re-checking, pre-write ownership fencing, and semantic post-write verification bound and recover from the residual race window.

### Strict whole-table failure on any single malformed row

Rejecting the entire Backlog Issue whenever any row has a typo or mismatched cell count enforces maximum schema hygiene. We rejected whole-table failure during Stage 1 reads because a single human formatting mistake on a low-priority row at the bottom of the queue should not stall the entire agent pool from claiming valid top-priority stories. Row-level skip-and-warn on reads combined with fail-safe aborts on targeted writes protects both availability and data integrity.

### Treating `CLOSED (NOT_PLANNED)` or missing prerequisites as satisfied

Checking only whether `state == "CLOSED"` (or treating missing issue numbers as already gone) simplifies prerequisite evaluation. We rejected this rule because a prerequisite closed as `NOT_PLANNED` signals a cancelled design or rejected dependency that usually invalidates downstream work, and a typo such as `#9999` must never silently unblock a story. Blocking with `backlog.prerequisite_anomaly` keeps humans in control of cancelled or broken dependencies.

### Full-body hash equality for post-write verification

Comparing the SHA-256 hash of the re-fetched Backlog Issue body against the body just written is simple to implement. We rejected full-body equality because a human who adds a new row or edits prose after the agent's write would trigger a false verification failure and risk having their new edit overwritten during retry. Semantic per-action predicates confirm the agent's mutation persisted while preserving unrelated human changes.

### Evaluating lock expiry from client local clocks

Comparing the commit message's `expires_at` timestamp against each agent's local system clock avoids reading HTTP `Date` headers or `committer.date`. We rejected client-clock expiry checks because drifted host or container clocks can cause agents to steal active locks prematurely or stall for minutes behind crashed locks. Anchoring expiry to GitHub's server-assigned `committer.date` and response `Date` header eliminates inter-agent clock skew.

## Consequences

### Positive

* Humans can edit prose, add explanatory notes or auxiliary tables, reorder rows, and skip pipe alignment in the GitHub web UI without breaking autonomous agents.
* Surgical line-and-cell patching keeps GitHub issue edit history readable and preserves untouched rows, extra columns, and surrounding text byte-for-byte.
* Server-clock expiry (`committer.date` + HTTP `Date` header + grace window), equal-jitter backoff, and pre-write ownership fencing eliminate inter-agent clock-skew bugs and protect against stalled-process overwrites.
* Semantic post-write verification and precondition re-checking recover automatically from concurrent human UI saves without silently overriding human reassignments or deletions.
* Strict prerequisite resolution prevents agents from claiming work blocked by `NOT_PLANNED` issues, typoed references, unparseable prose, or circular dependencies.

### Trade-offs and follow-up work

* Because GitHub's REST `DELETE /git/refs` lacks a server-side `expected_sha` precondition, a sub-second race remains possible if two agents simultaneously delete an expired lock; pre-write ownership fencing and post-write verification detect and recover from any collision, and a future revision could evaluate Git `--force-with-lease` if lock contention ever grows large.
* Preserving untouched rows verbatim means the live Backlog Issue table will not stay column-aligned (`MD060`) after manual web-UI edits or surgical agent updates; this is an intentional trade-off in favor of minimal diffs and human friendliness.
* Leaving `backlog.row_malformed` and `backlog.prerequisite_anomaly` read-only in Stage 1 Tier 3 prevents poll-driven comment spam on GitHub, which means operators rely on runner NDJSON logs (or future telemetry dashboards) to spot broken backlog rows or cancelled prerequisites promptly.
* If a human continuously edits the Backlog Issue while an agent attempts Stage 6 cleanup, the bounded retry (`locks.max_verify_retries: 1`) can exit with a diagnostic note on the closed issue rather than retrying indefinitely; a future central state ledger and outbox worker (Issue #19) can make backlog reconciliation eventually self-healing.

## Follow-up decisions

Subsequent ADRs and implementation stories build directly on this contract:

* Concrete parser, surgical row patcher, and `refs/fabrica/locks/backlog` lease client implementation and unit test suite (tracked in Issue #9)
* Outer runner implementation language, packaging, and downstream repository adoption model (established in [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md))
* Software factory telemetry database, central state ledger, and outbox-first GitHub writes that can eventually subsume or reconcile direct Backlog Issue mutations (tracked in Issue #19)
