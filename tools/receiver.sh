#!/usr/bin/env bash
# Shared by start-api and start-caddy. Never put credential values in arguments.

require_private_file() {
  local file="$1" mode
  if [[ ! -f "$file" || ! -r "$file" ]] ||
    ! mode="$(stat -Lc '%a' "$file" 2>/dev/null || stat -Lf '%Lp' "$file")" ||
    [[ "$mode" != *00 ]]; then
    err "Expected a readable, owner-only file at $file."
    exit 1
  fi
}

read_receiver_settings() {
  local dir="$1" config="$1/start-api.json"
  local settings app_id repos
  if [[ ! -f "$config" ]] || ! settings="$(jq -ers '
    select(length == 1) | .[0]
    | select(.webhook_app_id | tostring | test("^[1-9][0-9]*$"))
    | select(.webhook_repos | type == "array" and length > 0 and
        all(.[]; test("^[1-9][0-9]*:[1-9][0-9]*:[^,[:space:]/]+/[^,[:space:]/]+$")))
    | [.webhook_app_id, (.webhook_repos | join(","))] | @tsv
  ' "$config")"; then
    err "Invalid $config: expected webhook_app_id and a nonempty webhook_repos array."
    exit 1
  fi
  IFS=$'\t' read -r app_id repos <<< "$settings"
  RECEIVER_APP_ID="${FABRICA_TELEMETRY_WEBHOOK_APP_ID:-$app_id}"
  RECEIVER_REPOS="${FABRICA_TELEMETRY_WEBHOOK_REPOS:-$repos}"

  if [[ -n "${FABRICA_TELEMETRY_READ_TOKEN:-}" ]]; then
    RECEIVER_READ_TOKEN="$FABRICA_TELEMETRY_READ_TOKEN"
  else
    require_private_file "$dir/read.token"
    RECEIVER_READ_TOKEN="$(<"$dir/read.token")"
  fi
  if [[ -z "$RECEIVER_READ_TOKEN" || "$RECEIVER_READ_TOKEN" == *[[:space:]]* ]]; then
    err "Expected a nonempty receiver read token without whitespace."
    exit 1
  fi
}
