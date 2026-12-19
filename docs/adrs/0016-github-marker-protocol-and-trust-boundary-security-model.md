---
title: "ADR 0016: GitHub HTML Comment Marker Protocol and Trust-Boundary Security Model"
description: Establishes the canonical grammar, deterministic Markdown-stripping parser rules, three-tier authorship and scope trust-boundary model, and fail-closed anomaly telemetry contract for all GitHub HTML comment markers
author: Tim Park
ms.date: 2026-12-15
ms.topic: concept
subsystems:
  - agent
  - backlog
  - config
  - observability
keywords:
  - adr
  - html comment markers
  - trust boundary
  - security model
  - marker grammar
  - spoofing prevention
  - telemetry
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (adds optional `agents.trusted_logins` / `FABRICA_TRUSTED_AGENT_LOGINS` / `--trusted-agent-login` pool trust configuration to `.fabrica/config.yml`), [ADR 0003](./0003-stage-prompts-contracts-observability.md) (unifies the GitHub HTML comment marker grammar, expands the canonical value alphabet to support `[bot]` logins and `#<n>` issue refs while forbidding `--`, canonically specifies `fabrica:trace`, hardens marker parsing across all kinds, and adds the `marker.rejected` NDJSON telemetry event), and [ADR 0006](./0006-github-app-agent-identities.md) (requires trusted-pool verification for cross-agent `fabrica:review-claim` markers and adds `FABRICA_TRUSTED_AGENT_LOGINS` to `fabrica pool env` plus startup/`fabrica doctor` warnings); amended 2026-12-15 by [ADR 0022](./0022-native-pull-request-ergonomics.md) (registers the Tier 1 `fabrica:suggestion` Form A marker and `"pr_review_comment"` surface for runner-validated inline PR review suggestions with `is_trusted_peer_agent` pool-membership verification); amended 2026-12-17 by [ADR 0025](./0025-peer-finding-verification.md) (independent Stage 4 verification of prior blocking findings); amended 2026-12-18 by [ADR 0030](./0030-paired-hold-release.md); amended 2026-12-19 by [ADR 0038](./0038-stale-human-handoffs.md).
* Subsystems: `agent`, `backlog`, `config`, `observability`
* **Unified canonical grammar and versioning:** Every GitHub-persisted `<!-- fabrica:* -->` HTML comment conforms to one of two standalone-line syntactic forms—versioned key-value markers (`<!-- fabrica:<kind> v=<int> <key>=<value> ... -->`) or paired structural delimiters (`<!-- fabrica:<scope>:start -->` / `<!-- fabrica:<scope>:end -->`)—bounded to 1,024 UTF-8 bytes per line, using `[A-Za-z0-9._:@/#\[\]-]+` values with `--` forbidden (HTML5 comment-termination safety), rejecting duplicate keys fail-closed, and keeping local Copilot CLI stdout envelopes (`fabrica:output:start/end`) strictly outside GitHub marker parsing.
* **Complete active marker catalog (including canonical `fabrica:trace`):** Codifies the active GitHub marker kinds, including the [ADR 0030](./0030-paired-hold-release.md) `paired-hold` receipt, giving `fabrica:trace` its canonical schema, deterministic `trace_id` cryptographic cross-check, and single-cardinality invariant.
* **Mandatory shared Markdown-stripping parser (`crates/fabrica-core::marker`):** Every marker parser MUST execute a single shared deterministic stripping pipeline before extraction—stripping CommonMark/GFM fenced code blocks (` ``` ` and `~~~`), rejecting blockquote-prefixed lines (`>`) and indented code blocks (4+ spaces or tabs via `^ {0,3}<!--`), and suppressing lines inside multi-line HTML comments—so quoted examples, review discussions, or nested comments can never trigger state transitions.
* **Three-tier trust-boundary matrix with explicit `[bot]` pool verification:** Classifies every marker into **Tier 1 (Runner-Authored State)**, **Tier 2 (Authorized-Human Commands & Sign-Offs)**, or **Tier 3 (Authoritative Structural Delimiters)**. Because GitHub App `[bot]` installations are not repository collaborators and frequently carry `author_association: CONTRIBUTOR` or `NONE`, cross-agent Tier 1 trust is verified via `self_login`, an optional `origin/main`-only `agents.trusted_logins` allowlist (or `FABRICA_TRUSTED_AGENT_LOGINS`, emitted automatically by `fabrica pool env`), or verified collaborator `write`/`maintain`/`admin` permission for non-`[bot]` accounts—paired with mandatory entity, SHA, hash, and lineage scope checks. Tier 2 human commands and markers require a non-bot, non-agent `User` holding live repository `write`, `maintain`, or `admin` permission. Tier 3 delimiters are honored exclusively in the authoritative central Backlog Issue body.
* **Fail-closed anomaly handling and `marker.rejected` telemetry:** Untrusted, malformed, unsupported-version, wrong-surface, or out-of-scope markers are ignored fail-closed (never blocking legitimate idempotent resource creation or exhausting retry budgets; Tier 3 Backlog delimiters fail fast with `backlog.schema_error`) and emit redacted, per-poll-deduplicated `marker.rejected` NDJSON warnings with a closed `reason_code` enum, establishing one canonical security contract for `#171`, `#169`, `#170`, `#129`, and all future workflow ADRs.

## Context

Fabrica uses GitHub HTML comment markers (`<!-- fabrica:* -->`) across issues, pull requests, and security advisories as a distributed, human-auditable state machine that survives runner restarts and host changes without requiring an external database:

* `<!-- fabrica:attempt v=1 ... -->` and `<!-- fabrica:trace v=1 ... -->` ([ADR 0003](./0003-stage-prompts-contracts-observability.md))
* `<!-- fabrica:backlog:start -->` and `<!-- fabrica:backlog:end -->` ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md))
* `<!-- fabrica:review-claim v=1 ... -->` ([ADR 0006](./0006-github-app-agent-identities.md))
* `<!-- fabrica:idempotency v=1 ... -->` ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md), [ADR 0011](./0011-automated-issue-decomposition.md), [ADR 0015](./0015-periodic-security-review-workflow-topology.md))
* `<!-- fabrica:test-validity v=1 ... -->` ([ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md))
* `<!-- fabrica:decomposition ... -->`, `<!-- fabrica:decomposition-declined ... -->`, and `<!-- fabrica:lineage ... -->` ([ADR 0011](./0011-automated-issue-decomposition.md))
* `<!-- fabrica:security-finding v=1 ... -->` ([ADR 0015](./0015-periodic-security-review-workflow-topology.md))

As Fabrica expands beyond fixed feature delivery into automated decomposition (`#169`, `#170`), periodic security review ([ADR 0015](./0015-periodic-security-review-workflow-topology.md)), composable workflow topologies (`#129`), and future grooming/gardening/soak workflows (`#135`, `#136`, `#138`), fragmenting marker syntax and security rules across individual ADRs has already caused four concrete defects and security gaps:

1. **Predictable-marker spoofing (caught during PR `#153` review of ADR 0011; tracked in `#171`):** Because keys such as `fabrica:idempotency` (`decompose:<parent>:<proposal_id>:<local_id>`) are derivable from public comments, any user able to open an issue or comment on a public repository can pre-post a spoofed marker to hijack runner reuse, suppress findings, or manipulate workflow state unless authorship and entity/lineage scope are strictly verified.
2. **Parser and alphabet drift across existing Rust implementations:** `crates/fabrica-core/src/attempt.rs` currently restricts marker values to `[A-Za-z0-9._:@/-]+`, omitting `[` and `]` (needed by GitHub App `[bot]` logins such as `agent=octo-agent-beatriz[bot]`) and `#` (needed by `fabrica:lineage` `parent=#42`), while `crates/fabrica-core/src/convergence.rs` parses `fabrica:review-claim` with an unanchored inline regex and checks `comment.author == marker.agent` without verifying that the commenter belongs to the trusted agent pool (allowing an external user on a public repository to block Stage 4 peer review claims).
3. **GitHub App `[bot]` `author_association` mismatch:** GitHub App installations are not repository collaborators: `GET /repos/{owner}/{repo}/collaborators/{login}/permission` returns `404` for `[bot]` accounts, and GitHub routinely sets `author_association` to `CONTRIBUTOR` or `NONE` on comments and issues authored by installed `[bot]` agents. Checking `author_association in {OWNER, MEMBER, COLLABORATOR}` therefore rejects legitimate `[bot]` peers (for example on `fabrica:attempt type=review_failure`), whereas trusting `CONTRIBUTOR` opens public repositories to spoofing by any external contributor.
4. **Unspecified production marker (`fabrica:trace`):** `fabrica:trace` is emitted on every Stage 3 pull request and consumed by Stage 4, completion metrics, and the Telemetry API reconciler without a canonical grammar, cardinality rule, or tamper/fork verification spec.

This ADR establishes a single, binding protocol and trust-boundary security model governing all current and future GitHub HTML comment markers.

## Decisions

### 1. Canonical grammar, escaping rules, versioning, and active marker catalog

#### Scope boundary (GitHub-persisted surfaces vs. local transport)

* This protocol governs every `<!-- fabrica:... -->` HTML comment persisted on **GitHub Markdown surfaces**: issue bodies, issue comments, pull request bodies, top-level PR conversation comments, PR review bodies, the central Backlog Issue body, and GitHub Repository Security Advisory bodies.
* **Explicit exclusion:** `<!-- fabrica:output:start -->` and `<!-- fabrica:output:end -->` ([ADR 0003](./0003-stage-prompts-contracts-observability.md)) are local runner–Copilot CLI stdout JSON transport delimiters. They MUST NEVER be interpreted as GitHub state markers even if copied verbatim into a GitHub issue or pull request comment.
* **Adjacent human slash commands:** Plain-text human commands such as `/fabrica approve-split` and `/fabrica decline-split` ([ADR 0011](./0011-automated-issue-decomposition.md)) are not HTML comments, but MUST enforce the exact same Markdown code-stripping rules (Section 2), Tier 2 authorized-human verification (Section 3), and fail-closed telemetry posture (Section 4).

#### Two canonical syntactic forms

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Replace per-marker regex definitions with two unified standalone-line forms:

1. **Form A — Versioned key-value markers (state and command markers):**

   ```html
   <!-- fabrica:<kind> v=<int> <key>=<value> [<key>=<value> ...] -->
   ```

   Canonical line pattern (evaluated after Section 2 stripping):

   ```text
   ^ {0,3}<!-- fabrica:([a-z][a-z0-9-]*) ([a-z][a-z0-9_]*=[A-Za-z0-9._:@/#\[\]-]+(?: [a-z][a-z0-9_]*=[A-Za-z0-9._:@/#\[\]-]+)*) -->[ \t]*$
   ```

2. **Form B — Structural paired delimiters (no `v=` or `key=value` payload):**

   ```html
   <!-- fabrica:<scope>:start -->
   <!-- fabrica:<scope>:end -->
   ```

   Canonical line pattern (evaluated after Section 2 stripping):

   ```text
   ^ {0,3}<!-- fabrica:([a-z][a-z0-9-]*):(start|end) -->[ \t]*$
   ```

#### Token, escaping, delimiter, and versioning invariants

* **Standalone lines with 0–3 leading spaces:** Writers emit zero leading spaces, zero trailing spaces, and single ASCII spaces (`0x20`) between `<!--`, `fabrica:<kind>`, each `key=value` token, and `-->`. Parsers tolerate 0–3 leading ASCII spaces and trailing horizontal whitespace (`[ \t]*`). Lines with 4+ leading spaces or a leading tab are CommonMark indented code blocks and MUST NOT match. Mid-line markers embedded in prose, tables, links, or inline code spans MUST NOT match.
* **Kind and scope naming:** `<kind>` and `<scope>` match `^[a-z][a-z0-9-]*$` (lowercase ASCII kebab-case, max 48 bytes). Colons (`:`) are prohibited in Form A `<kind>` names and reserved exclusively for Form B `:start` / `:end` delimiters.
* **Key naming and uniqueness:** Keys match `^[a-z][a-z0-9_]*$` (lowercase ASCII `snake_case`, max 32 bytes). **Duplicate keys within a single marker are strictly invalid**; parsers MUST reject the entire marker fail-closed (`duplicate_key`) rather than applying first-wins or last-wins semantics (eliminating parser-differential smuggling).
* **Value alphabet and HTML comment termination safety:** Values match `^[A-Za-z0-9._:@/#\[\]-]+$` **and MUST NOT contain the double-hyphen sequence `--`**. Per the WHATWG HTML comment specification, `--` inside `<!-- ... -->` terminates or corrupts comment parsing across renderers. Writers MUST validate every value against both rules before formatting and return an explicit `MarkerError` on violation (never silently emitting empty strings or truncated markers).
  * `[` and `]` are included explicitly for GitHub App `[bot]` logins (`agent=octo-agent-alejandro[bot]`).
  * `#` is included explicitly for local GitHub issue references (`parent=#42`, `root=#42`).
* **No general string quoting or backslash escaping:** Markers encode only structured machine tokens (positive integers, 40-hex commit SHAs, 32-hex W3C trace IDs, 12-/16-hex SHA-256 prefixes, UTC RFC 3339 timestamps, GitHub logins, closed-enum slugs, and colon-delimited idempotency keys). Free-form human text, titles, or rationales MUST live in the visible Markdown body outside HTML comments.
* **Maximum line length:** Any candidate marker line exceeding `1024` UTF-8 bytes MUST be rejected fail-closed (`malformed_syntax`) prior to regex/token parsing.
* **Strict major versioning (`v=<int>`):**
  * All Form A writers MUST emit `v=1` as the first key-value token.
  * Parsers validate `v` as a positive base-10 integer matching the supported schema version(s) for `<kind>`. Unknown or future versions (`v=0`, `v=2`, etc.) MUST be ignored fail-closed (`unsupported_version`).
  * *Legacy compatibility exception:* Existing `fabrica:attempt` and `fabrica:trace` readers MAY continue defaulting an omitted `v` token to `1` for compatibility with minimal [ADR 0003](./0003-stage-prompts-contracts-observability.md) fixtures; all other existing kinds and all future kinds MUST require `v=` explicitly (`missing_required_field` if omitted).
* **Forward compatibility within a major version:** Writers emit keys in each kind's canonical order. Readers accept keys in any order, ignore unrecognized optional keys (provided they obey the valid key/value grammar and unique-key invariant), and ignore unrecognized closed-enum values on explicitly extensible fields (such as future `type=` values on `fabrica:attempt`). Breaking changes to required fields, value semantics, or trust rules MUST bump `v`.

#### Canonical specification of `fabrica:trace`

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md):** Elevate `fabrica:trace` from an illustrative example to a formally specified marker:

```html
<!-- fabrica:trace v=1 issue=42 trace_id=4d8f2a1c9b7e3051a6c4e2d8f0193b7a claimed_at=2026-12-10T18:05:12Z -->
```

* **Valid surface:** Pull request body (`pr.body`) only. Any `fabrica:trace` marker in an issue body, PR conversation comment, or review comment is rejected (`invalid_surface`).
* **Canonical key order and field invariants:**
  * `v` (required in writers; default `1` on legacy read): integer `1`.
  * `issue` (required): positive base-10 integer `>= 1` referencing a local issue in the target repository; MUST NOT equal the central Backlog Issue number (`scope_mismatch`).
  * `trace_id` (required): 32 lowercase hexadecimal characters (`^[0-9a-f]{32}$`, non-zero). Readers MUST recompute `expected = hex(SHA-256("fabrica:issue-trace:v1:" + lower(owner/repo) + "#" + issue)[0..16])` (substituting `00000000000000000000000000000001` if all zeros) and verify `trace_id == expected`; any mismatch fails closed (`scope_mismatch`).
  * `claimed_at` (required): UTC RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ` or fractional seconds with `Z`/`+00:00`).
* **Cardinality:** At most one distinct `fabrica:trace` marker may appear in a PR body. If two or more conflicting `fabrica:trace` markers appear in the same PR body, readers MUST reject the ambiguous markers (`duplicate_marker`) and fall back to authoritative closing-issue linkage (`Closes #<n>`) or GitHub timeline events.
* **Trust and cross-check:** Honored only on non-fork PRs (or PRs whose `pr.author` is a verified runner or repository write collaborator). If the PR body also contains an authoritative closing reference (`Closes #<m>` / `Fixes #<m>`) targeting a single local issue and `m != issue`, readers MUST reject the conflicting `fabrica:trace` anchor (`scope_mismatch`).

#### Complete catalog of active `<!-- fabrica:* -->` markers

| Marker kind                      | Form   | Governing ADR(s)                                                                                                                                                            | Trust tier | Canonical fields (writer order)                                        | Allowed GitHub surface(s)                       |
|----------------------------------|--------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------|------------------------------------------------------------------------|-------------------------------------------------|
| `fabrica:attempt`                | Form A | [0003](./0003-stage-prompts-contracts-observability.md)                                                                                                                     | Tier 1     | `v`, `type`, `count`, `head`, `[from]`, `[agent]`, `[at]`, `[credits]` | Top-level PR conversation comments              |
| `fabrica:trace`                  | Form A | [0003](./0003-stage-prompts-contracts-observability.md), 0016                                                                                                               | Tier 1     | `v`, `issue`, `trace_id`, `claimed_at`                                 | PR body                                         |
| `fabrica:review-claim`           | Form A | [0006](./0006-github-app-agent-identities.md)                                                                                                                               | Tier 1     | `v`, `agent`, `sha`, `state`                                           | Top-level PR conversation comments              |
| `fabrica:paired-hold`            | Form A | [0030](./0030-paired-hold-release.md)                                                                                                                                       | Tier 1     | `v`, `pr`, `issue`, `head`, `pr_event`, `issue_event`                  | Top-level PR conversation comments              |
| `fabrica:idempotency`            | Form A | [0007](./0007-telemetry-database-state-ledger-and-outbox.md), [0011](./0011-automated-issue-decomposition.md), [0015](./0015-periodic-security-review-workflow-topology.md) | Tier 1     | `v`, `key` (`<namespace>:<tokens>`)                                    | Issue/PR/comment/review/advisory body per op    |
| `fabrica:test-validity`          | Form A | [0010](./0010-deterministic-test-validity-and-suite-integrity.md)                                                                                                           | Tier 1     | `v`, `base`, `head`, `class`, `mode`, `verdict`                        | PR body (`## Validation` section)               |
| `fabrica:decomposition`          | Form A | [0011](./0011-automated-issue-decomposition.md)                                                                                                                             | Tier 1     | `v`, `id`, `hash`, `trigger`, `state`, `depth`                         | Top-level parent issue comments                 |
| `fabrica:decomposition-declined` | Form A | [0011](./0011-automated-issue-decomposition.md)                                                                                                                             | Tier 1     | `v`, `proposal`, `issue_hash`, `adr_hash`, `by`, `at`                  | Top-level parent issue comments                 |
| `fabrica:lineage`                | Form A | [0011](./0011-automated-issue-decomposition.md)                                                                                                                             | Tier 1     | `v`, `parent`, `root`, `depth`                                         | Child issue body                                |
| `fabrica:security-finding`       | Form A | [0015](./0015-periodic-security-review-workflow-topology.md)                                                                                                                | Tier 1     | `v`, `fp`, `category`, `severity`, `workflow`                          | Security Advisory body or `security` issue body |
| `fabrica:suggestion`             | Form A | [0022](./0022-native-pull-request-ergonomics.md)                                                                                                                            | Tier 1     | `v`, `head`, `start`, `end`, `side`, `sha256`                          | Inline PR review comments (`pr_review_comment`) |
| `fabrica:backlog:start` / `end`  | Form B | [0004](./0004-backlog-schema-parser-and-lock-protocol.md)                                                                                                                   | Tier 3     | *(paired delimiters; no key-value payload)*                            | Authoritative central Backlog Issue body only   |
| *(Reserved)* `fabrica:human-*`   | Form A | 0016 & future workflow ADRs (`#129`, `#135`, `#136`, `#138`)                                                                                                                | Tier 2     | `v`, target binding (`proposal`/`head`/`id`), action/decision tokens   | Target issue or PR top-level comments           |

Note: `fabrica:decomposition` with `state=proposed` is the canonical [ADR 0011](./0011-automated-issue-decomposition.md) proposal marker; `fabrica:decomposition-declined` is runner-authored in response to an authorized-human `/fabrica decline-split` command, recording the authorizing human in `by=<login>`.

### 2. Deterministic parsing hardening

Every Fabrica component that parses GitHub markers (runners, outbox dispatchers, and telemetry reconcilers) MUST call a single shared pure extraction pipeline in `crates/fabrica-core::marker` rather than maintaining ad-hoc per-module regexes.

Extraction executes in five deterministic steps:

1. **Line-ending normalization:** Iterate logical lines handling both LF (`\n`) and CRLF (`\r\n`) while preserving exact byte spans for surgical patchers ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)).
2. **Non-executable Markdown context stripping (MUST run before any marker matching):**
   * **CommonMark/GFM fenced code blocks:** Track opening fences of 3+ backticks (`` ` ``) or 3+ tildes (`~`) preceded by 0–3 ASCII spaces (rejecting backtick info strings that contain `` ` `` per CommonMark Section 4.5). Suppress every line inside the fence until a matching closing fence (same character, length `>=` opening length, 0–3 leading spaces, optional trailing whitespace only) or EOF.
   * **Blockquote isolation:** Lines matching `^ {0,3}>` are treated as quoted prose: they MUST NOT match markers and MUST NOT open or close top-level fenced code blocks (preventing a quoted blockquote fence from desynchronizing fence tracking for the remainder of a comment).
   * **Indented code blocks:** Standalone-line anchoring requires `^ {0,3}<!--`, rejecting 4-space and tab-indented CommonMark code blocks without heuristic paragraph tracking.
   * **Multi-line HTML comments:** Any line that opens an HTML comment (`<!--`) without closing it (`-->`) on the same line enters `in_multiline_comment` state; all subsequent lines through the line containing the closing `-->` are suppressed so an attacker cannot hide a nested `<!-- fabrica:... -->` line inside a multi-line comment or rely on parser differentials.
   * **Inline code and prose:** Standalone-line anchoring guarantees inline backtick examples (`` `<!-- fabrica:attempt ... -->` ``) and mid-sentence references never match.
3. **Grammar and token validation:** Enforce the 1,024-byte line cap, match Form A or Form B strictly, reject `--` inside any value, reject duplicate keys (`duplicate_key`), and verify `v=<int>` (`unsupported_version`).
4. **Surface verification:** Confirm that the caller-supplied `MarkerSurface` is in `<kind>`'s allowed surface set; otherwise reject (`invalid_surface`).
5. **Trust-tier authorship and scope verification:** Pass the parsed marker, entity metadata, and actor metadata through Section 3's trust evaluator before returning it to workflow logic.

### 3. Trust-tier matrix and authorship/permission verification

#### Resolving verified identities across GitHub App `[bot]` and `GH_TOKEN` pools

GitHub's API exposes different authorization signals for human users, machine-user accounts, and GitHub App `[bot]` installations:

* `GET /repos/{owner}/{repo}/collaborators/{login}/permission` returns authoritative repository permissions (`admin`, `maintain`, `write`, `triage`, `read`, `none`) for **human users and `GH_TOKEN` machine-user accounts**, but returns `404` for GitHub App `[bot]` accounts.
* `author_association` on issues, PRs, and comments authored by installed GitHub Apps is frequently `CONTRIBUTOR` or `NONE`, whereas external contributors on public repositories can also carry `CONTRIBUTOR` with zero write permissions.

Therefore, Fabrica defines two distinct, explicit actor predicates in `crates/fabrica-core::marker` (backed by `fabrica-github`):

1. **`is_trusted_runner(actor, repo_ctx)` (for Tier 1 runner-authored markers):** Evaluates `true` if and only if **at least one** of the following holds:
   * `actor.login` equals the runner's own authenticated login `self_login` (case-insensitive, resolved at startup via `GET /app` or `GET /user`); **OR**
   * `actor.login` is listed in the configured pool allowlist (`agents.trusted_logins` loaded strictly from `origin/main` `.fabrica/config.yml`, or operator-supplied `FABRICA_TRUSTED_AGENT_LOGINS` / `--trusted-agent-login`); **OR**
   * `actor` is a non-`[bot]` account (`actor.user_type == User` and `!actor.login.ends_with("[bot]")`) with verified live repository `write`, `maintain`, or `admin` permission via `GET /repos/{owner}/{repo}/collaborators/{login}/permission` (supporting `GH_TOKEN` machine-user pools and maintainer-remediated markers).

   Any `[bot]` account other than `self_login` that is **not** in the configured trusted pool allowlist is **untrusted fail-closed**. `author_association: CONTRIBUTOR` or `NONE` NEVER grants trust on its own.

2. **`is_authorized_human(actor, repo_ctx)` (for Tier 2 human commands and sign-offs):** Evaluates `true` if and only if **ALL** of the following hold:
   * `actor.user_type == User` (when returned by GitHub; rejecting `Bot`, `Mannequin`, `Organization`) **and** `!actor.login.ends_with("[bot]")` (case-insensitive);
   * `actor.login` is **not** `self_login` and **not** in `agents.trusted_logins` / configured bot exclusions (preventing `GH_TOKEN` machine-user agents from self-approving human-gated commands);
   * Live check via `GET /repos/{owner}/{repo}/collaborators/{login}/permission` returns `"write"`, `"maintain"`, or `"admin"` (matching [ADR 0002](./0002-issue-agent-lifecycle.md) Stage 6 and [ADR 0011](./0011-automated-issue-decomposition.md) Section 3). `author_association` alone is NEVER sufficient for Tier 2.

#### Three-tier trust model

| Tier                         | Marker kinds                                                                                                                                               | Actor verification rule                                                                                                           | Scope & integrity invariant                                                                                                                    | Failure behavior                                       |
|------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------|
| **Tier 1: Runner state**     | `attempt`, `trace`, `review-claim`, `idempotency`, `test-validity`, `decomposition`, `decomposition-declined`, `lineage`, `security-finding`, `suggestion` | `is_trusted_runner` (with tighter role checks per kind below; server-enforced advisory ACL on private Security Advisories)        | Must satisfy kind-specific entity, SHA, cryptographic hash, and companion-lineage checks below                                                 | Ignore fail-closed + emit `marker.rejected`            |
| **Tier 2: Authorized human** | `/fabrica approve-split`, `/fabrica decline-split`, future `fabrica:human-*` command/sign-off/override markers                                             | `is_authorized_human` (non-bot, non-agent `User` with live repository `write`, `maintain`, or `admin` permission)                 | Must reside on the target issue/PR conversation, bind to an active target ID/SHA/hash on that entity, and post-date the referenced proposal    | Ignore fail-closed + emit `marker.rejected`            |
| **Tier 3: Structural**       | `fabrica:backlog:start`, `fabrica:backlog:end`                                                                                                             | Authoritative issue-body boundary (GitHub restricts issue body edits to issue author or `issues: write` / `write`+ collaborators) | Valid **only** in the authoritative central Backlog Issue body (`backlog.issue` or unique `fabrica:backlog` open issue); strict 0-or-1 pairing | Fail fast (`backlog.schema_error`) + `marker.rejected` |

#### Per-kind Tier 1 authorship and entity/lineage scope rules

| Marker kind                                      | Specific actor rule                                                                                                                                                               | Mandatory entity / SHA / lineage scope check                                                                                                                                                                                                                                                               |
|--------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica:attempt` (`ci_fix`, `sync`, `feedback`) | `comment.author == pr.author` **and** (`pr.author == self_login` or `is_trusted_runner(pr.author)`)                                                                               | Top-level PR comment strictly after latest authorized `needs-human` removal; valid 40-hex `head`; deduplicated by `(type, head)` (`ci_fix`/`sync`) or `comment.id` (`feedback`)                                                                                                                            |
| `fabrica:attempt` (`review_failure`)             | `comment.author != pr.author` **and** `is_trusted_runner(comment.author)`                                                                                                         | Top-level PR comment strictly after latest authorized `needs-human` removal; `head == pr.head_sha`; deduplicated by `comment.id`                                                                                                                                                                           |
| `fabrica:trace`                                  | Non-fork PR (`head_repo == target_repo`) or `is_trusted_runner(pr.author)`                                                                                                        | PR body only; `issue >= 1` and `issue != backlog_issue`; `trace_id == deterministic_issue_trace_id(repo, issue)`; matches closing ref if present; single unambiguous marker                                                                                                                                |
| `fabrica:review-claim`                           | `comment.author == marker.agent` **and** `comment.author != pr.author` **and** `is_trusted_runner(comment.author)`                                                                | Top-level PR comment; `sha == pr.head_sha`; `now - comment.created_at < polling.review_claim_timeout_seconds`                                                                                                                                                                                              |
| `fabrica:paired-hold`                            | Self or explicitly trusted peer who applied both labels                                                                                                                           | Dedicated PR comment matching the current PR, head, linked issue and both label event IDs before the authorized PR release                                                                                                                                                                                 |
| `fabrica:idempotency`                            | `is_trusted_runner(author)` (preferring `author == self_login` when single-runner recovery suffices, or configured pool `trusted_logins` for peer handoff)                        | Exact `key` match **plus** operation-specific companion scope: ADR 0011 child issue MUST also carry verified `fabrica:lineage` with `parent=#<parent>`; ADR 0015 finding MUST carry matching `fabrica:security-finding fp=<16-hex>`; ADR 0007 outbox comment/review MUST reside on the exact target entity |
| `fabrica:test-validity`                          | Non-fork PR (`head_repo == target_repo`) and `is_trusted_runner(pr.author)`                                                                                                       | PR body `## Validation` section only; `head == pr.head_sha` and `base == effective_base_sha`                                                                                                                                                                                                               |
| `fabrica:decomposition`                          | `is_trusted_runner(comment.author)`                                                                                                                                               | Top-level comment on `#<parent>`; `id` MUST carry prefix `dec-<parent>-` binding the proposal to this exact parent issue; `hash` is 12-hex; `depth >= 1`                                                                                                                                                   |
| `fabrica:decomposition-declined`                 | `is_trusted_runner(comment.author)`                                                                                                                                               | Top-level comment on `#<parent>`; `proposal` MUST match a trusted `fabrica:decomposition` marker on `#<parent>`; suppresses re-proposal only while `issue_hash` and `adr_hash` match                                                                                                                       |
| `fabrica:lineage`                                | `is_trusted_runner(issue.author)`                                                                                                                                                 | Issue body only; `parent=#<p>` and `root=#<r>` are positive local issue numbers with `p != issue.number` (no self-loop) and `depth >= 1`                                                                                                                                                                   |
| `fabrica:security-finding`                       | On **Security Advisory**: server-enforced maintainer / `repository_advisories: write` ACL; on **Issue**: `is_trusted_runner(issue.author)` or `is_authorized_human(issue.author)` | Valid 16-hex lowercase `fp` matching the runner-computed finding fingerprint                                                                                                                                                                                                                               |
| `fabrica:suggestion`                             | `is_trusted_peer_agent(comment.author, pr.author, self_login, trusted_logins)` (explicit pool allowlist only; excludes collaborator-only human accounts)                          | `pr_review_comment` only; single per comment; `head == pr.head_sha` (+ `comment.commit_id` if present); `side == RIGHT`; exact `start`/`end` match; immediately following `suggestion` fence payload hashes to `sha256`                                                                                    |

### 4. Fail-closed anomaly handling and structured telemetry

#### Fail-closed security invariants

1. **Ignore untrusted markers, never corrupt state:** Any Tier 1 or Tier 2 marker failing grammar, version, surface, actor, or scope verification MUST be ignored—it never increments retry counters, never blocks peer review claims, never triggers approval/decline transitions, never suppresses security findings, and never short-circuits idempotent creation.
2. **Anti-squatting resilience on idempotency lookups:** When an untrusted issue or comment carries a predictable `fabrica:idempotency` key (such as `decompose:42:dec-42-1a2b3c4d:c1` or `security-finding:<fp>`), the runner MUST ignore the untrusted entity, emit `marker.rejected` (plus any workflow-specific anomaly event such as ADR 0011's `decomposition.failed` with `reason_code: "idempotency_marker_untrusted"`), and proceed to create the legitimate resource so an attacker cannot deny-of-service materialization or finding filing by pre-posting predictable keys.
3. **Fail fast on authoritative Backlog delimiter corruption:** Unlike Tier 1/2 comments, mismatched, inverted, or duplicated `fabrica:backlog:start` / `fabrica:backlog:end` delimiters inside the authoritative central Backlog Issue body MUST fail fast with `backlog.schema_error` ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)) and emit `marker.rejected` rather than guessing which table to patch.
4. **Poll-cycle deduplication (log-flood resistance):** Within a single poll cycle (and bounded per `run_id`), runners SHOULD deduplicate repeated `marker.rejected` events by `(entity_type, entity_number, comment_id, marker_kind, reason_code)` so an adversarial thread on a public repository cannot flood `stderr` logs or telemetry ingestion.

#### Canonical `marker.rejected` NDJSON event

**Amendment to [ADR 0003](./0003-stage-prompts-contracts-observability.md) Section 5:** Add `marker.rejected` to the canonical NDJSON event catalog alongside existing workflow events:

| Event name        | Level  | Required event-specific fields                                                                                          |
|-------------------|--------|-------------------------------------------------------------------------------------------------------------------------|
| `marker.rejected` | `warn` | `marker_kind`, `trust_tier`, `surface`, `entity_type`, `entity_number`, `comment_id`, `actor`, `reason_code`, `details` |

Field constraints:

* `marker_kind`: parsed `<kind>` (or `"unknown"` if `<kind>` itself failed syntax validation, capped at 48 chars).
* `trust_tier`: `"runner_state"` | `"authorized_human"` | `"structural"`.
* `surface`: `"issue_body"` | `"issue_comment"` | `"pr_body"` | `"pr_comment"` | `"pr_review"` | `"pr_review_comment"` | `"backlog_body"` | `"security_advisory"`.
* `entity_type`: `"issue"` | `"pr"` | `"advisory"`; `entity_number`: integer or `null`; `comment_id`: string or `null`.
* `actor`: GitHub login of the entity or comment author (or `"unknown"` if absent).
* `details`: bounded diagnostic string (`<= 256` chars), scrubbed through [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s four-layer `SecretRedactor`, never echoing raw untrusted body text. On public repositories with `security_review.redact_public_logs: true` ([ADR 0015](./0015-periodic-security-review-workflow-topology.md)), `details` MUST omit finding fingerprints (`fp`) for `security-finding` and `security-finding:*` idempotency markers on public console logs.

Canonical closed enum for `reason_code`:

| `reason_code`            | Meaning                                                                                                                                |
|--------------------------|----------------------------------------------------------------------------------------------------------------------------------------|
| `malformed_syntax`       | Line exceeded `1024` bytes, failed Form A/B grammar, contained `--` in a value, or had mismatched/inverted structural delimiters       |
| `duplicate_key`          | Marker repeated the same `key=` token more than once                                                                                   |
| `unsupported_version`    | Marker `v=<int>` is zero or not supported by the current runner                                                                        |
| `missing_required_field` | Required key for `<kind>` was omitted or failed value-format validation (e.g., invalid 40-hex SHA, non-positive integer, bad RFC 3339) |
| `invalid_surface`        | Marker appeared on a GitHub surface not permitted for `<kind>` (e.g., `fabrica:attempt` in an inline diff review comment)              |
| `untrusted_author`       | Author failed Tier 1 (`is_trusted_runner` / role check) or Tier 2 (`is_authorized_human` collaborator permission) verification         |
| `bot_not_allowed`        | A `[bot]` account or configured agent login attempted a Tier 2 authorized-human command or sign-off marker                             |
| `scope_mismatch`         | Entity, commit SHA, cryptographic `trace_id`, proposal ID, or companion `fabrica:lineage` / `fabrica:security-finding` binding failed  |
| `duplicate_marker`       | Multiple conflicting single-cardinality markers appeared on the same entity (e.g., two differing `fabrica:trace` lines in a PR body)   |

### 5. Configuration, crate placement, and new-marker registration checklist

#### Optional `.fabrica/config.yml` (`version: 1`) pool trust allowlist

**Amendment to [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0006](./0006-github-app-agent-identities.md):** Add an optional, backward-compatible `agents.trusted_logins` list to `.fabrica/config.yml`:

```yaml
# Optional extension to .fabrica/config.yml (version: 1)
agents:
  trusted_logins: [] # Explicit GitHub logins (e.g., "octo-agent-alejandro[bot]") trusted for cross-agent Tier 1 markers
```

* **Precedence:** Follows standard Fabrica precedence (`--trusted-agent-login` CLI flag > `FABRICA_TRUSTED_AGENT_LOGINS` comma-separated env var > `origin/main` `.fabrica/config.yml` `agents.trusted_logins` > empty list), with `self_login` always implicitly included.
* **Branch isolation:** `.fabrica/config.yml` is loaded strictly from `origin/main` (never from an untrusted PR worktree) and `.fabrica/**` is guarded by `merge.require_human_paths`, preventing PRs from expanding the trusted login set.
* **Operator ergonomics (`fabrica pool env` and `fabrica doctor`):** `fabrica pool env` automatically emits `FABRICA_TRUSTED_AGENT_LOGINS` containing every write-agent `<slug>[bot]` login recorded in `pool.json`. When a runner authenticates as a `[bot]` actor and the resolved trusted list contains no peer logins beyond `self_login`, `fabrica doctor` (and runner startup) logs a non-fatal warning noting that cross-agent `[bot]` Tier 1 markers (`review-claim`, `review_failure`, cross-agent `idempotency`) will fail closed until `agents.trusted_logins` or `FABRICA_TRUSTED_AGENT_LOGINS` is configured.

#### Crate placement (aligned with [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

| Crate               | Kind           | Responsibility under ADR 0016                                                                                                                                                                                                      |
|---------------------|----------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`      | Contract       | Pure `marker` module: Markdown/fence/multi-line-comment stripper, Form A/B parser & formatter, `TrustTier`/`MarkerSurface`/`MarkerRejectionReason` types, `trace` cryptographic verifier, and pure `TrustedActorPolicy` evaluation |
| `fabrica-github`    | Implementation | Hydrate `user.type` (`User`/`Bot`) on issue, PR, and comment DTOs; per-poll-cycle cached collaborator permission checks (`write`/`maintain`/`admin`)                                                                               |
| `fabrica-agent`     | Implementation | Wire `TrustedActorPolicy` across Stage 1–7, decomposition (`#169`, `#170`), and security review ([ADR 0015](./0015-periodic-security-review-workflow-topology.md)); emit deduplicated `marker.rejected` events                     |
| `fabrica-telemetry` | Implementation | Enforce `fabrica:trace` trust/cryptographic verification during GitHub timeline reconciliation                                                                                                                                     |
| `fabrica-runner`    | Binary         | Load `agents.trusted_logins` / `FABRICA_TRUSTED_AGENT_LOGINS`, emit `FABRICA_TRUSTED_AGENT_LOGINS` in `fabrica pool env`, and surface `[bot]` pool trust warnings in `fabrica doctor`                                              |

#### Mandatory checklist for future ADRs and workflows (`#171`, `#129`, `#135`, `#136`, `#138`)

Every new ADR or implementation introducing a GitHub HTML comment marker or `/fabrica` slash command MUST specify:

1. **Canonical schema:** Kebab-case `<kind>`, `v=1` version token, canonical key order, required/optional fields, and value types conforming to Section 1 (no `--`, no free-form prose, `<= 1024` bytes).
2. **Surface & cardinality:** Exact permitted `MarkerSurface`(s) and whether multiple markers per entity are allowed or rejected (`duplicate_marker`).
3. **Trust tier & scope predicate:** Explicit assignment to Tier 1, Tier 2, or Tier 3 plus the exact actor rule and entity/SHA/hash/lineage binding check.
4. **Shared parser reuse:** Parsing exclusively through `crates/fabrica-core::marker` (with fenced-code-block, blockquote, indented-code, and multi-line-comment stripping).
5. **Fail-closed telemetry:** Explicit confirmation of fail-closed rejection emitting `marker.rejected` (and public-repo redaction if any field could leak sensitive findings).

## Alternatives considered

### 1. Cryptographic HMAC or Ed25519 signatures inside HTML comment markers

Embedding a `sig=<base64>` HMAC or asymmetric signature inside every `<!-- fabrica:* -->` comment was considered to prove runner authorship without configuring `agents.trusted_logins`. We rejected it because GitHub already authenticates every issue, PR, and comment author server-side (`user.login`, `user.type`, collaborator permission APIs, and private Security Advisory ACLs). Custom signatures would require distributing and rotating shared signing keys across every container and local developer machine, bloat comment payloads, and *still* require entity/SHA/lineage scope checks to prevent an attacker from replaying a legitimately signed marker copied from another issue or PR.

### 2. Moving all distributed workflow state out of GitHub comments into Git refs or a mandatory database

Storing retry counters, review claims, trace anchors, and decomposition state exclusively in hidden Git refs (`refs/fabrica/state/...`) or requiring [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2's central ledger eliminates HTML comment parsing. We rejected mandatory off-comment state because GitHub comments keep workflow history transparent to human reviewers, preserve zero-infrastructure Phase 1 operation, avoid unbounded per-PR Git ref creation and cleanup, and remain fully compatible with opting into Phase 2 ledger mode later.

### 3. Relying solely on GitHub `author_association` (`OWNER`/`MEMBER`/`COLLABORATOR`)

Using `author_association` alone avoids adding `agents.trusted_logins` and avoids collaborator permission API calls. We rejected it due to two opposite security and correctness failures: (a) installed GitHub App `[bot]` agents routinely receive `author_association: CONTRIBUTOR` or `NONE`, breaking legitimate peer `[bot]` review claims and failure markers; (b) `author_association` does not reliably distinguish bots from humans or reflect live collaborator permission revocations required for Tier 2 human sign-offs.

### 4. Allowing per-feature marker regexes with local conventions

Continuing to let each ADR define its own regex and ad-hoc author checks avoided refactoring `attempt.rs` and `convergence.rs`. We rejected this because production code already drifted (omitting `[bot]` brackets in `attempt.rs`, omitting standalone-line anchoring and pool trust checks in `convergence.rs`, and leaving `fabrica:trace` unspecified), and every upcoming workflow ADR (`#129`, `#135`, `#136`, `#138`) would risk reintroducing spoofing vectors.

## Consequences

* **Eliminates marker spoofing and DoS vectors across public and private repositories:** External users and third-party bots can no longer forge `fabrica:idempotency` reuse, block Stage 4 peer review via fake `fabrica:review-claim` comments, inflate `fabrica:attempt` counters, hijack `fabrica:trace` timelines from fork PRs, or trigger Tier 2 human commands.
* **Fixes existing `[bot]` and parser inconsistencies:** Expanding the canonical value alphabet to include `[`, `]`, and `#` (while forbidding `--`) resolves `AttemptMarker::format_comment_line` failures for `[bot]` agents and unifies `fabrica:review-claim` and `fabrica:lineage` under one parser.
* **Single contract for downstream work:** `#171` (`docs/AGENTS.md` convention update), `#169` and `#170` (ADR 0011 decomposition and materialization), `#129` (composable workflow topologies), and [ADR 0015](./0015-periodic-security-review-workflow-topology.md) security-finding deduplication can all reference one canonical protocol and shared `fabrica-core::marker` module.
* **Explicit pool allowlist requirement for multi-bot pools:** Operators running multi-agent GitHub App `[bot]` pools must configure `agents.trusted_logins` in `.fabrica/config.yml` or pass `FABRICA_TRUSTED_AGENT_LOGINS` (mitigated automatically by `fabrica pool env` and surfaced clearly by `fabrica doctor`).
* **Modest read API overhead for Tier 2 and non-`[bot]` checks:** Live collaborator permission checks add bounded read requests when evaluating Tier 2 human commands or non-`[bot]` markers, mitigated via per-poll-cycle in-memory caching in `fabrica-github`.

## Follow-up decisions

1. **Shared `crates/fabrica-core::marker` module and existing parser migration:** Implement the unified Markdown-stripping pipeline, Form A/B grammar, `TrustedActorPolicy`, `agents.trusted_logins` / `FABRICA_TRUSTED_AGENT_LOGINS` (`fabrica pool env` + `fabrica doctor`), `user.type` hydration in `fabrica-github`, and `marker.rejected` NDJSON telemetry, migrating `fabrica:attempt`, `fabrica:trace`, `fabrica:review-claim`, and `fabrica:backlog:start/end` onto it.
2. **Document marker trust-boundary rules in `docs/AGENTS.md` (`#171`):** Add a concise convention bullet pointing contributors and agents to ADR 0016's checklist (routing through the Stage 6 human merge gate because `docs/AGENTS.md` is a reserved path).
3. **Implement ADR 0011 decomposition planning and materialization (`#169`, `#170`):** Build `fabrica:decomposition`, `fabrica:decomposition-declined`, `fabrica:lineage`, `fabrica:idempotency`, and `/fabrica approve-split|decline-split` directly on `crates/fabrica-core::marker` and ADR 0016 trust tiers.
4. **Composable workflow topologies (`#129`) and future workflows (`#135`, `#136`, `#138`, `#20`, `#22`):** Require all newly introduced GitHub state/command markers to register in ADR 0016's catalog and pass through `crates/fabrica-core::marker`.
