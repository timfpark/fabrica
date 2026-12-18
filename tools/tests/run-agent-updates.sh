#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-updates.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"
export HOME="$PWD/home" CALLER="$PWD" SOURCE="$PWD/upstream" CHECKOUT="$PWD/interactive"
export PATH="$PWD/bin:$PATH" CARGO_TARGET_DIR="build output"
unset CARGO_BUILD_TARGET
mkdir -p bin "$HOME" "$SOURCE/tools"
git -C "$SOURCE" init -q -b trunk
cp "$REPO_ROOT/tools/run-agent" "$SOURCE/tools/"
commit() {
  git -C "$1" add .
  git -C "$1" -c user.name=Fixture -c user.email=fixture@example.com commit -qm "$2"
}
echo original > "$SOURCE/source"
commit "$SOURCE" initial
first="$(git -C "$SOURCE" rev-parse HEAD)"
git clone -q "$SOURCE" "$CHECKOUT"
git -C "$CHECKOUT" switch -qc feature
echo feature > "$CHECKOUT/source"
commit "$CHECKOUT" feature
feature="$(git -C "$CHECKOUT" rev-parse HEAD)"
echo staged > "$CHECKOUT/source"
git -C "$CHECKOUT" add source
echo unstaged > "$CHECKOUT/source"
echo private > "$CHECKOUT/untracked"
cp "$CHECKOUT/.git/index" original-index

cat > bin/cargo <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
sha="$(git rev-parse HEAD)"
[[ "$1" == build && "$FABRICA_GIT_SHA" == "${sha:0:12}" ]]
[[ ! "$PWD" -ef "$CHECKOUT" && ! -e untracked && -z "$(git status --porcelain)" ]]
[[ "$(cat source)" == "$(git show HEAD:source)" && "$*" == *"--manifest-path $PWD/Cargo.toml"* ]]
echo "$sha" >> "$CALLER/builds"
if [[ -n "${WAIT_FOR_PEER:-}" ]]; then
  for ((i = 0; i < 100; i++)); do
    grep -q 'Waiting for another' "$CALLER/peer.log" 2>/dev/null && break
    /bin/sleep 0.1
  done
  grep -q 'Waiting for another' "$CALLER/peer.log"
fi
release="$CARGO_TARGET_DIR/release"
mkdir -p "$release"
if [[ "${WRONG_VERSION:-}" == 1 ]]; then sha=wrong; fi
printf '#!/usr/bin/env bash\nsha=%s\n' "$sha" > "$release/fabrica"
cat "$CALLER/runner" >> "$release/fabrica"
chmod +x "$release/fabrica"
[[ "${FAIL_BUILD:-}" != 1 ]]
EOF

cat > runner <<'EOF'
set -euo pipefail
if [[ "$1" == version ]]; then
  echo "fabrica (${sha:0:12}, fixture)"
  exit 0
fi
echo "$sha" >> "$CALLER/runs"
[[ "$PWD" -ef "$CALLER" && "${CARGO_TARGET_DIR:-}" == "${EXPECTED_TARGET:-}" ]]
[[ "$*" == "run --exit-on-main-update --update-baseline-sha $sha --update-repo-dir $CHECKOUT" ]]
if [[ -e advance ]]; then
  mv advance "$SOURCE/source"
  git -C "$SOURCE" -c user.name=Fixture -c user.email=fixture@example.com commit -qam advance
  exit 75
fi
exit "${RUN_STATUS:-0}"
EOF

cat > bin/sleep <<'EOF'
#!/usr/bin/env bash
if [[ "$1" == 1 && ! -d "$CHECKOUT/.git/fabrica-run-agent-update.lock" ]]; then exit 43; fi
exec /bin/sleep "$@"
EOF
chmod +x bin/cargo bin/sleep
trap 'cat ./*.log >&2' ERR
export EXPECTED_TARGET="$CARGO_TARGET_DIR"
agent=("$CHECKOUT/tools/run-agent" --max-runs 1 --retry-delay 1)

check_cleanup() {
  [[ ! -e "$CHECKOUT/.git/fabrica-run-agent-update.lock" ]]
  [[ "$(git -C "$CHECKOUT" worktree list --porcelain | grep -c '^worktree ')" == 1 ]]
}

# The first builder waits until the second supervisor has encountered its lock.
WAIT_FOR_PEER=1 "${agent[@]}" 2>first.log &
builder=$!
for ((i = 0; i < 100; i++)); do
  [[ ! -e builds ]] || break
  kill -0 "$builder" || break
  sleep 0.1
done
[[ -e builds ]]
"${agent[@]}" 2>peer.log
wait "$builder"
[[ "$(cat builds)" == "$first" && "$(cat runs)" == "$(printf '%s\n%s' "$first" "$first")" ]]
check_cleanup

echo advanced > advance
"$CHECKOUT/tools/run-agent" --max-runs 2 --retry-delay 1 2>restart.log
second="$(git -C "$SOURCE" rev-parse HEAD)"
[[ "$second" != "$first" && "$(tail -2 runs)" == "$(printf '%s\n%s' "$first" "$second")" ]]
[[ "$(cat builds)" == "$(printf '%s\n%s' "$first" "$second")" ]]
[[ "$(git -C "$CHECKOUT" symbolic-ref --short HEAD)" == feature ]]
[[ "$(git -C "$CHECKOUT" rev-parse HEAD)" == "$feature" ]]
cmp original-index "$CHECKOUT/.git/index"
[[ "$(cat "$CHECKOUT/source")" == unstaged && "$(cat "$CHECKOUT/untracked")" == private ]]
check_cleanup

git -C "$CHECKOUT" switch -q --detach
rm runs
expect_retry() {
  local status=0
  "${agent[@]}" 2>failure.log || status=$?
  [[ "$status" == 43 && ! -e runs ]]
  grep -q "$1" failure.log
  check_cleanup
}
mv upstream offline
expect_retry 'fetch.*failed'
mv offline upstream
unset CARGO_TARGET_DIR EXPECTED_TARGET
echo next > "$SOURCE/source"
commit "$SOURCE" next
third="$(git -C "$SOURCE" rev-parse HEAD)"
FAIL_BUILD=1 expect_retry 'cargo build failed'
WRONG_VERSION=1 expect_retry 'did not report expected commit'
status=0
RUN_STATUS=78 "$CHECKOUT/tools/run-agent" --retry-delay 1 2>duplicate.log || status=$?
[[ "$status" == 78 && "$(cat runs)" == "$third" ]]
[[ "$(git -C "$CHECKOUT" rev-parse HEAD)" == "$feature" ]]
[[ -z "$(git -C "$CHECKOUT" symbolic-ref -q HEAD || true)" ]]
check_cleanup
