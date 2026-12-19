#!/usr/bin/env bash
set -euo pipefail

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly TESTS_DIR
TEST_REPO_ROOT="$(cd "${TESTS_DIR}/../.." && pwd)"
readonly TEST_REPO_ROOT

# shellcheck source=../check
source "${TEST_REPO_ROOT}/tools/check"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-check-adr.XXXXXX")"
readonly TMP_ROOT
trap 'rm -rf "$TMP_ROOT"' EXIT

PASS_COUNT=0
FAIL_COUNT=0

pass_test() {
  PASS_COUNT=$((PASS_COUNT + 1))
}

fail_test() {
  local name="$1"
  local detail="$2"
  printf 'FAIL: %s: %s\n' "$name" "$detail" >&2
  FAIL_COUNT=$((FAIL_COUNT + 1))
}

assert_passes() {
  local name="$1"
  local adr_dir="$2"
  local output=""
  if output="$(check_adr_integrity "$adr_dir" 2>&1)"; then
    pass_test
  else
    fail_test "$name" "expected pass, but failed with output: ${output}"
  fi
}

assert_fails_with() {
  local name="$1"
  local adr_dir="$2"
  local expected_substring="$3"
  local output=""
  if output="$(check_adr_integrity "$adr_dir" 2>&1)"; then
    fail_test "$name" "expected failure containing '${expected_substring}', but passed"
    return 0
  fi
  if [[ "$output" == *"$expected_substring"* ]]; then
    pass_test
  else
    fail_test "$name" "expected output containing '${expected_substring}', got: ${output}"
  fi
}

create_valid_fixture() {
  local dir="$1"
  mkdir -p "$dir"

  cat > "${dir}/0001-first-decision.md" <<'EOF'
---
title: "ADR 0001: First Decision"
description: Synthetic first ADR fixture
ms.date: 2026-12-13
subsystems:
  - repo
  - tools
keywords:
  - example
---

## Decision summary

* Status: Accepted (2026-12-13); amended 2026-12-13 by [ADR 0002](./0002-second-decision.md) (`backtick` note)
* See [ADR 0002 details](./0002-second-decision.md#details) and [titled link](./0002-second-decision.md "ADR 0002").
* Inline code example `./8888-inline-example.md` is ignored.

```markdown
Fenced code example [ADR 9999](./9999-fenced-example.md) is ignored.
```
EOF

  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: 'ADR 0002: Second Decision'
description: Synthetic second ADR fixture
ms.date: 2026-12-13
subsystems: [agent]
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0001](./0001-first-decision.md)

## Details

Builds on [ADR 0001](./0001-first-decision.md).
EOF

  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index of architectural decisions
ms.date: 2026-12-13
---

## Purpose

Record amendments as `amends [ADR NNNN](./NNNN-slug.md)`.

## Records

| ADR                               | Title           | Subsystems      | Status   |
|-----------------------------------|-----------------|-----------------|----------|
| [0001](./0001-first-decision.md)  | First Decision  | `tools`, `repo` | Accepted |
| [0002](./0002-second-decision.md) | Second Decision | `agent`         | Accepted |
EOF
}

test_clean_fixture_passes() {
  local dir="${TMP_ROOT}/clean"
  create_valid_fixture "$dir"
  assert_passes "clean_fixture_passes" "$dir"
}

test_real_repo_adrs_pass() {
  assert_passes "real_repo_adrs_pass" "${TEST_REPO_ROOT}/docs/adrs"
}

test_records_columns() {
  local dir="${TMP_ROOT}/records-columns"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
## Records
| ADR | Subsystems | Title | Status |
|---|---|---|---|
| [0001](./0001-first-decision.md) | `tools`, `repo` | agent | Accepted |
| [0002](./0002-second-decision.md) | `agent` | Second \| Decision | Accepted |
EOF
  assert_passes "subsystems_before_title" "$dir"

  cat > "${dir}/README.md" <<'EOF'
## Records
| ADR | Title \| Notes | Status | Subsystems | Summary |
|---|---|---|---|---|
| [0002](./0002-second-decision.md) | Second \| Decision | Accepted | `agent` | Later |
| [0001](./0001-first-decision.md) | First | Accepted | `tools`, `repo` | Earlier |
EOF
  assert_passes "escaped_pipes_and_reordered_status" "$dir"
  sed 's/`agent`/`other`/' "${dir}/README.md" > "${dir}/index"
  mv "${dir}/index" "${dir}/README.md"
  assert_fails_with "drift_after_escaped_pipe" "$dir" "missing 'agent'"
}

test_required_records_headers() {
  local dir="${TMP_ROOT}/records-headers"
  create_valid_fixture "$dir"
  cp "${dir}/README.md" "${dir}/original"
  local header
  for header in ADR Subsystems Status; do
    sed "s/${header}/Other/" "${dir}/original" > "${dir}/README.md"
    assert_fails_with "missing_${header}" "$dir" "missing ${header} column"
    sed "s/Title/${header}/" "${dir}/original" > "${dir}/README.md"
    assert_fails_with "duplicate_${header}" "$dir" "duplicate ${header} column"
  done
  sed 's/| ADR  *| Title/| Title | ADR/' "${dir}/original" > "${dir}/README.md"
  assert_fails_with "misplaced_adr" "$dir" "ADR must be the first column"
}

test_decision_summary_required() {
  local dir="${TMP_ROOT}/summary"
  create_valid_fixture "$dir"
  local adr="${dir}/0002-second-decision.md"
  cat > "$adr" <<'EOF'
---
title: "ADR 0002: Second Decision"
description: Missing summary
subsystems: [agent]
---

```markdown
## Decision summary

Only an example.
```
EOF
  assert_fails_with "missing_summary" "$dir" "0002-second-decision.md: missing '## Decision summary'"
  printf '\n## Decision summary\n\n   \n## Context\n\nNot a summary.\n' >> "$adr"
  assert_fails_with "empty_summary" "$dir" "0002-second-decision.md: empty '## Decision summary'"
}

test_summary_comments() {
  local dir="${TMP_ROOT}/summary-comments"
  create_valid_fixture "$dir"
  local adr="${dir}/0002-second-decision.md"
  sed '/^## Decision summary/,$d' "$adr" > "${dir}/header"
  cp "${dir}/header" "$adr"
  printf '<!--\n## Decision summary\n-->\n## Context\n' >> "$adr"
  assert_fails_with "commented_heading" "$dir" "0002-second-decision.md: missing '## Decision summary'"

  cp "${dir}/header" "$adr"
  printf '## Decision summary\n\n<!-- draft -->\n<!--\nMore notes\n-->\n' >> "$adr"
  assert_fails_with "comment_only_summary" "$dir" "0002-second-decision.md: empty '## Decision summary'"
  printf '<!-- before -->Visible decision.<!-- after -->\n' >> "$adr"
  assert_passes "visible_summary_beside_comments" "$dir"
}

test_subsystem_list_items() {
  local dir="${TMP_ROOT}/subsystem-items"
  create_valid_fixture "$dir"
  local adr="${dir}/0001-first-decision.md"
  cp "$adr" "${dir}/original"
  sed 's/^  - repo$/  - repo, tools/; /^  - tools$/d' "${dir}/original" > "$adr"
  assert_fails_with "combined_block_item" "$dir" "missing 'repo, tools'"

  sed '/^subsystems:/,/^  - tools$/c\
subsystems: ["repo, tools"]
' "${dir}/original" > "$adr"
  assert_fails_with "combined_flow_item" "$dir" "missing 'repo, tools'"
  sed "s/\"repo, tools\"/'repo', \"tools\"/" "$adr" > "${dir}/quoted"
  mv "${dir}/quoted" "$adr"
  assert_passes "reordered_quoted_flow_items" "$dir"
}

test_subsystem_drift_fails() {
  local dir="${TMP_ROOT}/subsystems"
  create_valid_fixture "$dir"
  sed 's/`tools`, `repo`/`repo`, `config`/' "${dir}/README.md" > "${dir}/index"
  mv "${dir}/index" "${dir}/README.md"
  local output=""
  if output="$(check_adr_integrity "$dir" 2>&1)"; then
    fail_test "subsystem_drift" "expected mismatched tags to fail"
  elif [[ "$output" == *"docs/adrs/README.md:"* && "$output" == *"docs/adrs/0001-first-decision.md"* &&
          "$output" == *"missing 'tools'"* && "$output" == *"unexpected 'config'"* ]]; then
    pass_test
  else
    fail_test "subsystem_drift" "expected both tag differences and paths, got: ${output}"
  fi
}

test_duplicate_adr_prefix_fails() {
  local dir="${TMP_ROOT}/dup-prefix"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-colliding-decision.md" <<'EOF'
---
title: "ADR 0002: Colliding Decision"
description: Duplicate ADR prefix fixture
ms.date: 2026-12-13
---

## Decision summary

Collides with 0002-second-decision.md.
EOF
  local output=""
  if output="$(check_adr_integrity "$dir" 2>&1)"; then
    fail_test "duplicate_adr_prefix_fails" "expected failure, but passed"
    return 0
  fi
  if [[ "$output" == *"duplicate ADR number 0002"* && "$output" == *"0002-colliding-decision.md"* && "$output" == *"0002-second-decision.md"* ]]; then
    pass_test
  else
    fail_test "duplicate_adr_prefix_fails" "unexpected output: ${output}"
  fi
}

test_mismatched_frontmatter_title_number_fails() {
  local dir="${TMP_ROOT}/bad-title-num"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: "ADR 0003: Wrong Number"
description: Mismatched frontmatter title prefix
ms.date: 2026-12-13
---

## Decision summary

Mismatched number.
EOF
  assert_fails_with "mismatched_frontmatter_title_number_fails" "$dir" "must start with 'ADR 0002:'"
}

test_missing_adr_prefix_in_title_fails() {
  local dir="${TMP_ROOT}/missing-title-prefix"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: "Second Decision Without Prefix"
description: Missing ADR prefix in title
ms.date: 2026-12-13
---

## Decision summary

Missing prefix.
EOF
  assert_fails_with "missing_adr_prefix_in_title_fails" "$dir" "must start with 'ADR 0002:'"
}

test_empty_title_after_adr_prefix_fails() {
  local dir="${TMP_ROOT}/empty-title-after-prefix"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: "ADR 0002:"
description: Empty title text after prefix
ms.date: 2026-12-13
---

## Decision summary

Empty title text.
EOF
  assert_fails_with "empty_title_after_adr_prefix_fails" "$dir" "must start with 'ADR 0002:'"
}

test_missing_readme_fails() {
  local dir="${TMP_ROOT}/missing-readme"
  create_valid_fixture "$dir"
  rm -f "${dir}/README.md"
  assert_fails_with "missing_readme_fails" "$dir" "missing ADR index file"
}

test_missing_records_section_fails() {
  local dir="${TMP_ROOT}/missing-records"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index without Records heading
ms.date: 2026-12-13
---

## Purpose

No records section here.
EOF
  assert_fails_with "missing_records_section_fails" "$dir" "missing '## Records' section"
}

test_missing_readme_row_fails() {
  local dir="${TMP_ROOT}/missing-row"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index missing ADR 0002
ms.date: 2026-12-13
---

## Records

| ADR                              | Title          | Status   |
|----------------------------------|----------------|----------|
| [0001](./0001-first-decision.md) | First Decision | Accepted |
EOF
  assert_fails_with "missing_readme_row_fails" "$dir" "missing Records table entry for 'docs/adrs/0002-second-decision.md'"
}

test_duplicate_readme_row_fails() {
  local dir="${TMP_ROOT}/dup-row"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index with duplicate row
ms.date: 2026-12-13
---

## Records

| ADR                               | Title           | Status   |
|-----------------------------------|-----------------|----------|
| [0001](./0001-first-decision.md)  | First Decision  | Accepted |
| [0001](./0001-first-decision.md)  | First Duplicate | Accepted |
| [0002](./0002-second-decision.md) | Second Decision | Accepted |
EOF
  assert_fails_with "duplicate_readme_row_fails" "$dir" "duplicate ADR Records entry for './0001-first-decision.md'"
}

test_readme_label_prefix_mismatch_fails() {
  local dir="${TMP_ROOT}/label-mismatch"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index with mismatched link label
ms.date: 2026-12-13
---

## Records

| ADR                               | Title           | Status   |
|-----------------------------------|-----------------|----------|
| [0001](./0001-first-decision.md)  | First Decision  | Accepted |
| [0009](./0002-second-decision.md) | Second Decision | Accepted |
EOF
  assert_fails_with "readme_label_prefix_mismatch_fails" "$dir" "does not match target filename './0002-second-decision.md'"
}

test_dangling_readme_link_fails() {
  local dir="${TMP_ROOT}/dangling-readme"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index with dangling link
ms.date: 2026-12-13
---

## Records

| ADR                               | Title           | Status   |
|-----------------------------------|-----------------|----------|
| [0001](./0001-first-decision.md)  | First Decision  | Accepted |
| [0002](./0002-second-decision.md) | Second Decision | Accepted |
| [0099](./0099-ghost-decision.md)  | Ghost Decision  | Accepted |
EOF
  assert_fails_with "dangling_readme_link_fails" "$dir" "points to missing file 'docs/adrs/0099-ghost-decision.md'"
}

test_malformed_readme_entry_fails() {
  local dir="${TMP_ROOT}/malformed-entry"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index with malformed entry
ms.date: 2026-12-13
---

## Records

| ADR                                  | Title           | Status   |
|--------------------------------------|-----------------|----------|
| [ADR 0001](./0001-first-decision.md) | First Decision  | Accepted |
| [0002](./0002-second-decision.md)    | Second Decision | Accepted |
EOF
  assert_fails_with "malformed_readme_entry_fails" "$dir" "invalid ADR Records entry '[ADR 0001](./0001-first-decision.md)'"
}

test_broken_relative_link_in_status_line_fails() {
  local dir="${TMP_ROOT}/broken-status-link"
  create_valid_fixture "$dir"
  cat > "${dir}/0001-first-decision.md" <<'EOF'
---
title: "ADR 0001: First Decision"
description: Broken amendment link after valid link on same line
ms.date: 2026-12-13
---

## Decision summary

* Status: Accepted (2026-12-13); amended by [ADR 0002](./0002-second-decision.md) and [ADR 0014](./0014-stale-renumbered.md)
EOF
  assert_fails_with "broken_relative_link_in_status_line_fails" "$dir" "broken relative ADR link './0014-stale-renumbered.md'"
}

test_broken_relative_link_with_fragment_fails() {
  local dir="${TMP_ROOT}/broken-fragment-link"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: "ADR 0002: Second Decision"
description: Broken fragment link
ms.date: 2026-12-13
---

## Decision summary

See [ADR 0015](./0015-missing.md#decision-summary).
EOF
  assert_fails_with "broken_relative_link_with_fragment_fails" "$dir" "broken relative ADR link './0015-missing.md'"
}

test_broken_relative_link_in_readme_body_and_summary_fails() {
  local dir="${TMP_ROOT}/broken-readme-body"
  create_valid_fixture "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Index with broken links outside column 1
ms.date: 2026-12-13
---

## Purpose

See [ADR 0098](./0098-purpose-broken.md).

## Records

| ADR                               | Title           | Summary                                             |
|-----------------------------------|-----------------|-----------------------------------------------------|
| [0001](./0001-first-decision.md)  | First Decision  | Superseded by [ADR 0097](./0097-summary-broken.md). |
| [0002](./0002-second-decision.md) | Second Decision | Valid summary.                                      |
EOF
  local output=""
  if output="$(check_adr_integrity "$dir" 2>&1)"; then
    fail_test "broken_relative_link_in_readme_body_and_summary_fails" "expected failure, but passed"
    return 0
  fi
  if [[ "$output" == *"./0098-purpose-broken.md"* && "$output" == *"./0097-summary-broken.md"* ]]; then
    pass_test
  else
    fail_test "broken_relative_link_in_readme_body_and_summary_fails" "expected both broken links reported, got: ${output}"
  fi
}

test_case_mismatched_relative_link_fails() {
  local dir="${TMP_ROOT}/case-mismatch"
  create_valid_fixture "$dir"
  cat > "${dir}/0002-second-decision.md" <<'EOF'
---
title: "ADR 0002: Second Decision"
description: Case mismatch link
ms.date: 2026-12-13
---

## Decision summary

See [ADR 0001](./0001-First-Decision.md).
EOF
  assert_fails_with "case_mismatched_relative_link_fails" "$dir" "broken relative ADR link './0001-First-Decision.md'"
}

test_empty_adrs_dir_with_dangling_readme_fails() {
  local dir="${TMP_ROOT}/empty-adrs-dangling-readme"
  mkdir -p "$dir"
  cat > "${dir}/README.md" <<'EOF'
---
title: Architecture Decision Records
description: Empty ADRs directory with dangling entry
ms.date: 2026-12-13
---

## Records

| ADR                              | Title          | Status   |
|----------------------------------|----------------|----------|
| [0001](./0001-missing-file.md)   | Missing File   | Accepted |
EOF
  assert_fails_with "empty_adrs_dir_with_dangling_readme_fails" "$dir" "points to missing file 'docs/adrs/0001-missing-file.md'"
}

test_cli_end_to_end() {
  local stub_bin="${TMP_ROOT}/stub-bin"
  local repo="${TMP_ROOT}/e2e-repo"
  mkdir -p "$stub_bin" "${repo}/tools/tests" "${repo}/docs/adrs"

  cat > "${stub_bin}/markdownlint-cli2" <<EOF
#!/usr/bin/env bash
if [[ "\${1:-}" == "--help" ]]; then
  printf 'markdownlint-cli2 v${MARKDOWNLINT_CLI2_VERSION} (stub)\n'
fi
exit 0
EOF
  chmod +x "${stub_bin}/markdownlint-cli2"

  cp "${TEST_REPO_ROOT}/tools/check" "${repo}/tools/check"
  cp "${TEST_REPO_ROOT}/${MARKDOWNLINT_CONFIG}" "${repo}/${MARKDOWNLINT_CONFIG}"
  chmod +x "${repo}/tools/check"
  cp "${TEST_REPO_ROOT}/.markdownlint.json" "${repo}/.markdownlint.json"
  cp "${TEST_REPO_ROOT}/rust-toolchain.toml" "$repo/"

  cat > "${repo}/README.md" <<'EOF'
---
title: E2E Fixture
description: Synthetic E2E fixture repository
ms.date: 2026-12-13
---

## Overview

Fixture repository.
EOF

  create_valid_fixture "${repo}/docs/adrs"

  git -C "$repo" init -q
  mkdir -p "${repo}/nested guide" "${repo}/packages/member/src" "${repo}/implicit/src" "${repo}/crates/nonmember"
  local guide="${repo}/nested guide/AGENTS.md"
  awk '1; END { for (i = NR; i < 299; i++) print "Guide line" }' "${repo}/README.md" > "$guide"
  git -C "$repo" add -- "nested guide/AGENTS.md"
  cp "$guide" "${repo}/AGENTS.md"
  printf 'Untracked line 300\n' >> "${repo}/AGENTS.md"
  cat > "${repo}/Cargo.toml" <<'EOF'
[workspace]
members = ["packages/*"] # not crates/nonmember
resolver = "2"
EOF
  touch "${repo}/packages/member/src/lib.rs" "${repo}/implicit/src/lib.rs"
  cat > "${repo}/packages/member/Cargo.toml" <<'EOF'
[package]
name = "member"
version = "0.1.0"
edition = "2024"

[package.metadata.fabrica]
kind = "contract"

[dependencies]
implicit = { path = "../../implicit" }
EOF
  cat > "${repo}/implicit/Cargo.toml" <<'EOF'
[package]
name = "implicit"
version = "0.1.0"
edition = "2024"

[package.metadata.fabrica]
kind = "kit"
EOF
  cp "${repo}/README.md" "${repo}/packages/member/README.md"
  cp "${repo}/README.md" "${repo}/implicit/README.md"

  local output=""

  # 1. --help documents ADR integrity check
  if output="$("${repo}/tools/check" --help 2>&1)" && [[ "$output" == *"ADR integrity"* ]]; then
    pass_test
  else
    fail_test "cli_help_documents_adr_check" "expected 'ADR integrity' in --help output, got: ${output}"
  fi

  # 2. A tracked 299-line guide passes; an untracked 300-line guide is out of scope.
  if output="$(PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp 2>&1)"; then
    pass_test
  else
    fail_test "cli_e2e_clean_passes" "expected exit 0, got: ${output}"
  fi

  printf 'Unterminated line 300' >> "$guide"
  if output="$(PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp 2>&1)"; then
    fail_test "cli_guide_limit" "expected a 300-line guide to fail"
  elif [[ "$output" == *"nested guide/AGENTS.md: 300 lines"* ]]; then
    pass_test
  else
    fail_test "cli_guide_limit" "expected path and logical line count, got: ${output}"
  fi
  cp "${repo}/README.md" "$guide"
  local member
  for member in packages/member implicit; do
    rm "${repo}/${member}/README.md"
    if output="$(PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp 2>&1)"; then
      fail_test "cli_member_readme" "expected missing ${member}/README.md to fail"
    elif [[ "$output" == *"${member}/README.md: missing"* ]]; then
      pass_test
    else
      fail_test "cli_member_readme" "expected ${member}/README.md path, got: ${output}"
    fi
    cp "${repo}/README.md" "${repo}/${member}/README.md"
  done

  # 3. Introduce duplicate ADR number and verify full check fails
  cat > "${repo}/docs/adrs/0002-duplicate.md" <<'EOF'
---
title: "ADR 0002: Duplicate"
description: Colliding ADR number
ms.date: 2026-12-13
---

## Decision summary

Duplicate.
EOF

  if output="$(PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp 2>&1)"; then
    fail_test "cli_e2e_duplicate_fails" "expected non-zero exit on duplicate ADR number, but passed"
  elif [[ "$output" == *"duplicate ADR number 0002"* ]]; then
    pass_test
  else
    fail_test "cli_e2e_duplicate_fails" "expected duplicate ADR error, got: ${output}"
  fi

  # 4. Path-scoped run on unrelated README.md skips ADR check
  if output="$(cd "$repo" && PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp README.md 2>&1)"; then
    pass_test
  else
    fail_test "cli_e2e_unrelated_path_skips_adr_check" "expected README.md-only check to pass, got: ${output}"
  fi

  # 5. Path-scoped run on docs/adrs enforces ADR check
  if output="$(cd "$repo" && PATH="${stub_bin}:${PATH}" "${repo}/tools/check" --allow-default-branch --skip-rust --skip-webapp docs/adrs 2>&1)"; then
    fail_test "cli_e2e_docs_adrs_path_enforces_adr_check" "expected docs/adrs check to fail on duplicate ADR, but passed"
  elif [[ "$output" == *"duplicate ADR number 0002"* ]]; then
    pass_test
  else
    fail_test "cli_e2e_docs_adrs_path_enforces_adr_check" "expected duplicate ADR error, got: ${output}"
  fi
}

main() {
  test_clean_fixture_passes
  test_real_repo_adrs_pass
  test_records_columns
  test_required_records_headers
  test_decision_summary_required
  test_summary_comments
  test_subsystem_list_items
  test_subsystem_drift_fails
  test_duplicate_adr_prefix_fails
  test_mismatched_frontmatter_title_number_fails
  test_missing_adr_prefix_in_title_fails
  test_empty_title_after_adr_prefix_fails
  test_missing_readme_fails
  test_missing_records_section_fails
  test_missing_readme_row_fails
  test_duplicate_readme_row_fails
  test_readme_label_prefix_mismatch_fails
  test_dangling_readme_link_fails
  test_malformed_readme_entry_fails
  test_broken_relative_link_in_status_line_fails
  test_broken_relative_link_with_fragment_fails
  test_broken_relative_link_in_readme_body_and_summary_fails
  test_case_mismatched_relative_link_fails
  test_empty_adrs_dir_with_dangling_readme_fails
  test_cli_end_to_end

  printf 'ADR integrity tests: %d passed, %d failed\n' "$PASS_COUNT" "$FAIL_COUNT"
  if [[ "$FAIL_COUNT" -ne 0 ]]; then
    exit 1
  fi
}

main "$@"
