#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-launchers.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

export HOME="$TMP_ROOT/home" XDG_CONFIG_HOME="$TMP_ROOT/config"
export CHECKOUT="$TMP_ROOT/fabrica"
mkdir -p "$CHECKOUT/tools" "$CHECKOUT/deploy" "$TMP_ROOT/bin" "$TMP_ROOT/caller/build output"
cp "$REPO_ROOT/tools/"{run-agent,start-api,start-caddy,receiver.sh} "$CHECKOUT/tools/"
cp "$REPO_ROOT/deploy/Caddyfile.local" "$CHECKOUT/deploy/"
cp "$REPO_ROOT/rust-toolchain.toml" "$CHECKOUT/"
git -C "$CHECKOUT" init -q
git -C "$CHECKOUT" add tools deploy rust-toolchain.toml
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
if [[ "$1" == pool ]]; then
  [[ "$*" == "pool env --name alejandro"* ]]
  [[ "${FABRICA_TELEMETRY_READ_TOKEN:-}" != fixture-read-secret ]]
  printf 'export FABRICA_REPO=%s\n' "${6:-demo/widget}"
  exit 0
fi
[[ "$PWD" -ef "$CALLER" && "$CARGO_TARGET_DIR" == "build output" ]]
[[ "$*" == "${EXPECTED_CMD:-run --once}" ]]
if [[ -n "${EXPECTED_CMD:-}" ]]; then
  [[ "${FABRICA_TELEMETRY_READ_TOKEN:-}" == "${EXPECTED_READ_TOKEN:-}" ]]
  [[ "${FABRICA_LOG_FORMAT:-}" == "${EXPECTED_FORMAT:-}" ]]
fi
touch "$CALLER/ran"
EOF

cat > api-stub <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$PWD" -ef "$CALLER" && "$CARGO_TARGET_DIR" == "build output" ]]
[[ "$*" == *"--database-url local.db"* ]]
if [[ -n "${EXPECTED_READ_TOKEN:-}" ]]; then
  [[ "$*" != *"--allow-insecure-no-auth"* && "$*" != *"$EXPECTED_READ_TOKEN"* ]]
  [[ "$FABRICA_TELEMETRY_READ_TOKEN" == "$EXPECTED_READ_TOKEN" ]]
  [[ "$FABRICA_TELEMETRY_WEBHOOK_APP_ID" == 123 ]]
  [[ "$FABRICA_TELEMETRY_WEBHOOK_REPOS" == "${EXPECTED_REPOS:-456:789:demo/widget,456:790:demo/tools}" ]]
  [[ "$FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE" == "$XDG_CONFIG_HOME/fabrica/receiver/github.key" ]]
else
  [[ "$*" == *"--allow-insecure-no-auth"* && -z "${FABRICA_TELEMETRY_WEBHOOK_APP_ID:-}" ]]
fi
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
unset FABRICA_TELEMETRY_READ_TOKEN FABRICA_TELEMETRY_WEBHOOK_APP_ID \
  FABRICA_TELEMETRY_WEBHOOK_REPOS FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE
api=("$CHECKOUT/tools/start-api" --no-ui --no-github-sync --bind 127.0.0.1:8090 --database-url local.db)
"${api[@]}" --dry-run 2>launcher.log
[[ ! -e built && ! -e ran ]]
"${api[@]}" 2>launcher.log
[[ -f built && -f ran ]]
rm built ran
status=0
FAIL_BUILD=1 "${api[@]}" 2>launcher.log || status=$?
[[ "$status" == 42 && -f built && ! -e ran ]]
rm built

receiver="$XDG_CONFIG_HOME/fabrica/receiver"
mkdir -p "$receiver"
printf '%s\n' '{"webhook_app_id":123,"webhook_repos":["456:789:demo/widget","456:790:demo/tools"]}' > "$receiver/start-api.json"
if "${api[@]}" 2>launcher.log; then exit 1; fi
[[ ! -e built ]]
grep -q 'read.token' launcher.log
printf 'fixture-read-secret\n' > "$receiver/read.token"
chmod 644 "$receiver/read.token"
if "${api[@]}" --dry-run 2>launcher.log; then exit 1; fi
grep -q 'owner-only' launcher.log
chmod 600 "$receiver/read.token"
"${api[@]}" --dry-run 2>launcher.log
grep -q 'Read auth: *required' launcher.log
if grep -q 'fixture-read-secret' launcher.log; then exit 1; fi
EXPECTED_READ_TOKEN=fixture-read-secret "${api[@]}" 2>launcher.log
FABRICA_TELEMETRY_READ_TOKEN=override EXPECTED_READ_TOKEN=override \
  FABRICA_TELEMETRY_WEBHOOK_REPOS=456:999:demo/other EXPECTED_REPOS=456:999:demo/other \
  "${api[@]}" 2>launcher.log

cat > "$TMP_ROOT/bin/caddy" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" != *fixture-password* && "$*" != *fixture-read-secret* ]]
if [[ "$1" == hash-password ]]; then
  [[ "$(cat)" == fixture-password ]]
  echo fixture-hash
  exit 0
fi
[[ "$1" == "$EXPECTED_ACTION" && "$5" -ef "$CHECKOUT/deploy/Caddyfile.local" ]]
[[ "$FABRICA_TELEMETRY_READ_TOKEN" == fixture-read-secret && "$FABRICA_DASHBOARD_HASH" == fixture-hash ]]
[[ "$FABRICA_WAKEUP_QUERY" == "repo=demo/widget repo=demo/tools" ]]
touch "$CALLER/$1"
EOF
chmod +x "$TMP_ROOT/bin/caddy"
proxy="$CHECKOUT/tools/start-caddy"
printf 'fixture-password\n' > "$receiver/dashboard.password"
chmod 644 "$receiver/dashboard.password"
if "$proxy" 2>launcher.log; then exit 1; fi
grep -q 'owner-only' launcher.log
chmod 600 "$receiver/dashboard.password"
EXPECTED_ACTION=validate "$proxy" --dry-run >launcher.log 2>&1
[[ -f validate && ! -e run ]]
if grep -Eq 'fixture-(password|read-secret|hash)' launcher.log; then exit 1; fi
EXPECTED_ACTION=run "$proxy" 2>launcher.log
[[ -f run ]]
if FABRICA_TELEMETRY_WEBHOOK_REPOS='456:789:demo/*' "$proxy" 2>launcher.log; then exit 1; fi
grep -q 'Invalid webhook repository' launcher.log

unset FABRICA_LOG_FORMAT
pooled=("$CHECKOUT/tools/run-agent" --agent alejandro --no-pull --max-runs 1)
EXPECTED_CMD=run "${pooled[@]}" 2>launcher.log
printf '%s\n' '{"webhook_app_id":123,"webhook_repos":["456:789:demo/widget"],"wakeup_url":"https://private.example:8443","agent_log_format":"pretty"}' > "$receiver/start-api.json"
chmod 600 "$receiver/start-api.json"
EXPECTED_CMD='run --wakeup-url https://private.example:8443' EXPECTED_FORMAT=pretty \
  EXPECTED_READ_TOKEN=fixture-read-secret "${pooled[@]}" 2>launcher.log
grep -q 'Using private wakeups for demo/widget' launcher.log
if grep -q 'fixture-read-secret' launcher.log; then exit 1; fi
FABRICA_LOG_FORMAT=json FABRICA_TELEMETRY_READ_TOKEN=override \
  EXPECTED_CMD='run --wakeup-url https://private.example:8443' EXPECTED_FORMAT=json \
  EXPECTED_READ_TOKEN=override "${pooled[@]}" 2>launcher.log

mv "$receiver/read.token" "$receiver/saved.token"
EXPECTED_CMD='run --repo demo/other' "${pooled[@]}" -- --repo demo/other 2>launcher.log
EXPECTED_CMD='run --once' "${pooled[@]}" --once 2>launcher.log
EXPECTED_CMD=run "${pooled[@]}" --no-receiver-config 2>launcher.log
EXPECTED_CMD='run --wakeup-url=https://other.example' \
  "${pooled[@]}" -- --wakeup-url=https://other.example 2>launcher.log
if "${pooled[@]}" 2>launcher.log; then exit 1; fi
grep -q 'read.token' launcher.log
mv "$receiver/saved.token" "$receiver/read.token"

printf '%s\n' '{"webhook_app_id":123,"webhook_repos":["456:789:demo/widget"],"wakeup_url":"http://private.example"}' > "$receiver/start-api.json"
if "${pooled[@]}" 2>launcher.log; then exit 1; fi
grep -q 'bare HTTPS wakeup_url' launcher.log

printf '{}\n' > "$receiver/start-api.json"
if "${api[@]}" --dry-run 2>launcher.log; then exit 1; fi
grep -q 'Invalid .*start-api.json' launcher.log
"${api[@]}" --no-receiver-config 2>launcher.log
