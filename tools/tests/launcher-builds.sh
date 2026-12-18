#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-launchers.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

export HOME="$TMP_ROOT/home" XDG_CONFIG_HOME="$TMP_ROOT/config"
export CHECKOUT="$TMP_ROOT/fabrica"
mkdir -p "$CHECKOUT/tools" "$TMP_ROOT/bin" "$TMP_ROOT/caller/build output"
cp "$REPO_ROOT/tools/run-agent" "$REPO_ROOT/tools/start-api" "$CHECKOUT/tools/"
cp "$REPO_ROOT/rust-toolchain.toml" "$CHECKOUT/"
git -C "$CHECKOUT" init -q
git -C "$CHECKOUT" add tools rust-toolchain.toml
git -C "$CHECKOUT" -c user.name=Fixture -c user.email=fixture@example.com commit -qm "test: seed launcher fixture"
sha="$(git -C "$CHECKOUT" rev-parse HEAD)"
export SHORT_SHA="${sha:0:12}"

cd "$TMP_ROOT/caller"
printf '[toolchain]\nchannel = "1.75.0"\n' > rust-toolchain.toml
export CALLER="$PWD"
export PATH="$TMP_ROOT/bin:$PATH"
export CARGO_TARGET_DIR="build output" CARGO_BUILD_TARGET="test-triple"

cat > "$TMP_ROOT/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
touch "$CALLER/built"
[[ "$1" == build && "$PWD" -ef "$CHECKOUT" ]] || {
  echo "Expected Cargo to build in the Fabrica checkout" >&2
  exit 1
}
[[ "$CARGO_TARGET_DIR" -ef "$CALLER/build output" && "$CARGO_BUILD_TARGET" == test-triple ]]
release="$CARGO_TARGET_DIR/$CARGO_BUILD_TARGET/release"
mkdir -p "$release"
case "$*" in
  *"--bin fabrica-telemetry-api"*) cp "$CALLER/api-stub" "$release/fabrica-telemetry-api" ;;
  *"--bin fabrica"*)
    [[ "$FABRICA_GIT_SHA" == "$SHORT_SHA" ]]
    cp "$CALLER/agent-stub" "$release/fabrica"
    ;;
  *) exit 1 ;;
esac
# A failed build can leave an executable with the expected SHA on disk.
if [[ "${FAIL_BUILD:-}" == 1 ]]; then
  exit 42
fi
EOF

cat > agent-stub <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == version ]]; then
  touch "$CALLER/verified"
  echo "fabrica ($SHORT_SHA, test)"
  exit 0
fi
[[ "$PWD" -ef "$CALLER" && "$CARGO_TARGET_DIR" == "build output" ]]
[[ "$*" == "run --once" ]]
touch "$CALLER/ran"
EOF

cat > api-stub <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$PWD" -ef "$CALLER" && "$CARGO_TARGET_DIR" == "build output" ]]
[[ "$*" == *"--database-url local.db"* ]]
touch "$CALLER/ran"
EOF

# Stop the supervisor at its first retry, even if preparation always fails.
printf '#!/usr/bin/env bash\nexit 43\n' > "$TMP_ROOT/bin/sleep"
chmod +x "$TMP_ROOT/bin/cargo" "$TMP_ROOT/bin/sleep" agent-stub api-stub

trap 'cat launcher.log >&2' ERR
agent=("$CHECKOUT/tools/run-agent" --no-pull --max-runs 1 --retry-delay 1 --once)
cache="$CARGO_TARGET_DIR/fabrica-agent-bins/fabrica-$SHORT_SHA"
status=0
FAIL_BUILD=1 "${agent[@]}" 2>launcher.log || status=$?
[[ "$status" == 43 && -f built && ! -e verified && ! -e ran && ! -e "$cache" ]]
[[ ! -e "$CHECKOUT/.git/fabrica-run-agent-update.lock" ]]
rm built
"${agent[@]}" 2>launcher.log
[[ -f built && -f verified && -f ran && -x "$cache" ]]
rm built verified ran
"${agent[@]}" 2>launcher.log
[[ ! -e built && -f verified && -f ran ]]
rm ran

echo local >> "$CHECKOUT/rust-toolchain.toml"
cp "$cache" clean-cache
"${agent[@]}" 2>launcher.log
[[ -f built && -f ran ]]
grep -q "fabrica-$SHORT_SHA-dirty-" launcher.log
cmp clean-cache "$cache"
rm built ran

export FABRICA_TELEMETRY_INGEST_TOKEN=fixture
api=("$CHECKOUT/tools/start-api" --no-ui --no-github-sync --bind 127.0.0.1:8090 --database-url local.db)
"${api[@]}" --dry-run 2>launcher.log
[[ ! -e built && ! -e ran ]]
"${api[@]}" 2>launcher.log
[[ -f built && -f ran ]]
rm built ran
status=0
FAIL_BUILD=1 "${api[@]}" 2>launcher.log || status=$?
[[ "$status" == 42 && -f built && ! -e ran ]]
