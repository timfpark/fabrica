#!/usr/bin/env bash
set -euo pipefail

LOCK="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/backlog-lock"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-backlog-lock-test.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT
export TMPDIR="$TMP_ROOT" PATH="$TMP_ROOT:$PATH"
unset FABRICA_BACKLOG_GH_USER

cat > "$TMP_ROOT/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
status=200
case "$6 $7" in
  "GET user") body='{"login":"tester"}' ;;
  "GET repos/test/repo") body='{"default_branch":"main"}' ;;
  "GET repos/test/repo/git/ref/heads/main") body='{"object":{"sha":"head"}}' ;;
  "GET repos/test/repo/git/commits/head") body='{"tree":{"sha":"tree"}}' ;;
  "GET repos/test/repo/git/ref/fabrica/locks/backlog") status=404; body='{}' ;;
  "POST repos/test/repo/git/commits")
    cat > "$TMPDIR/commit.json"
    status=201
    body='{"sha":"lock","committer":{"date":"2026-12-18T00:00:00Z"}}'
    ;;
  "POST repos/test/repo/git/refs") status=201; body='{}' ;;
  *) echo "Unexpected request: $6 $7" >&2; exit 1 ;;
esac
printf 'HTTP/2 %s\n\n%s\n' "$status" "$body"
EOF
chmod +x "$TMP_ROOT/gh"

acquire() {
  "$LOCK" acquire --repo test/repo --state-file "$TMP_ROOT/state.json" --json "$@"
}

help="$("$LOCK" --help)"
for purpose in groom decompose; do
  [[ "$help" == *"$purpose"* ]]
  acquire --purpose "$purpose" --dry-run |
    jq -e --arg purpose "$purpose" '.dry_run and .purpose == $purpose' >/dev/null
  [[ ! -e "$TMP_ROOT/commit.json" ]]

  acquire --purpose="$purpose" --issue 42 >/dev/null
  jq -e --arg purpose "$purpose" \
    '.message | split("\n") | map(select(startswith("purpose:"))) == ["purpose: " + $purpose]' \
    "$TMP_ROOT/commit.json" >/dev/null
  rm "$TMP_ROOT/commit.json"
done

status=0
error="$(acquire --purpose unknown 2>&1)" || status=$?
[[ "$status" == 2 && "$error" == *"Invalid --purpose 'unknown'"* ]]
[[ "$error" == *groom* && "$error" == *decompose* ]]
