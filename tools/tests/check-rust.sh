#!/usr/bin/env bash
set -euo pipefail

repo="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-check-rust.XXXXXX")"
trap 'rm -rf "$repo"' EXIT
mkdir "$repo/tools"
cp "$(dirname "${BASH_SOURCE[0]}")/../check" "$repo/tools/check"
cd "$repo"
touch Cargo.toml

# shellcheck source=../check
source ./tools/check

cargo() {
  printf '%s\n' "$*" >> "$repo/commands"
  [[ "$1" != check || "${FAIL_CHECK:-0}" == 0 ]]
}

run_rust() (
  : > "$repo/commands"
  parse_args "$@"
  check_rust > "$repo/output"
)

expect_commands() {
  local flags="$1"
  diff -u - "$repo/commands" <<EOF
fmt --all -- --check
check --locked -p fabrica-core --all-targets
build --workspace${flags} --locked
clippy --workspace --all-targets${flags} --locked -- -D warnings
test --workspace${flags} --locked
EOF
}

run_rust
expect_commands ""
run_rust --skip-webapp
expect_commands " --no-default-features"
run_rust --skip-rust
if [[ -s "$repo/commands" ]]; then
  echo "Expected --skip-rust to skip all Rust commands" >&2
  cat "$repo/commands" >&2
  exit 1
fi

if FAIL_CHECK=1 run_rust; then
  echo "Expected a failed standalone check to fail Rust validation" >&2
  exit 1
fi
expect_commands ""
