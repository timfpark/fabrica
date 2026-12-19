#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-cli.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

mkdir -p "$TMP_ROOT/bin" "$TMP_ROOT/caller/build output"
cd "$TMP_ROOT/caller"
export EXPECTED_ROOT="$REPO_ROOT"
export CALLER="$PWD"
export PATH="$TMP_ROOT/bin:$PATH"
export CARGO_TARGET_DIR="build output"
export CARGO_BUILD_TARGET="test-triple"

cat > "$TMP_ROOT/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1" == build && "$PWD" -ef "$EXPECTED_ROOT" ]] || {
  echo "Expected Cargo to build in the Fabrica checkout" >&2
  exit 1
}
[[ "$CARGO_TARGET_DIR" -ef "$CALLER/build output" ]] || {
  echo "Expected a caller-relative target directory" >&2
  exit 1
}
if [[ -n "${FAIL_BUILD:-}" ]]; then
  exit 42
fi
release="$CARGO_TARGET_DIR/$CARGO_BUILD_TARGET/release"
mkdir -p "$release"
cp "$CALLER/cli-stub" "$release/fabrica"
EOF

cat > cli-stub <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$PWD" -ef "$CALLER" && "$CARGO_TARGET_DIR" == "build output" ]]
[[ $# == 3 && "$1" == onboard && "$2" == "two words" && -z "$3" ]]
exit 23
EOF
chmod +x "$TMP_ROOT/bin/cargo" cli-stub

status=0
"$REPO_ROOT/tools/cli" onboard "two words" "" || status=$?
if [[ "$status" != 23 ]]; then
  echo "Expected CLI to receive the caller's directory and arguments and exit 23, got $status" >&2
  exit 1
fi

status=0
FAIL_BUILD=1 "$REPO_ROOT/tools/cli" onboard "two words" "" || status=$?
if [[ "$status" != 42 ]]; then
  echo "Expected build failure 42 instead of running the stale CLI, got $status" >&2
  exit 1
fi
