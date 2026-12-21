#!/usr/bin/env bash
# Shared by the local launchers. Never put credential values in arguments.

require_private_file() {
  local file="$1" mode
  if [[ ! -f "$file" || ! -r "$file" ]] ||
    ! mode="$(stat -Lc '%a' "$file" 2>/dev/null || stat -Lf '%Lp' "$file")" ||
    [[ "$mode" != *00 ]]; then
    err "Expected a readable, owner-only file at $file."
    exit 1
  fi
}

read_receiver_config() {
  local config="$1/start-api.json"
  local settings app_id repos
  if [[ ! -f "$config" ]] || ! settings="$(jq -ers '
    select(length == 1) | .[0]
    | select(.webhook_app_id | tostring | test("^[1-9][0-9]*$"))
    | select(.webhook_repos | type == "array" and length > 0 and
        all(.[]; test("^[1-9][0-9]*:[1-9][0-9]*:[^,[:space:]/]+/[^,[:space:]/]+$")))
    | select(.wakeup_url == null or (.wakeup_url | type == "string" and length > 0))
    | [.webhook_app_id, (.webhook_repos | join(","))]
      + (if .wakeup_url == null then [] else [.wakeup_url, .agent_log_format] end)
    | @tsv
  ' "$config")"; then
    err "Invalid $config: expected webhook_app_id, a nonempty webhook_repos array and optional wakeup_url."
    exit 1
  fi
  IFS=$'\t' read -r app_id repos RECEIVER_WAKEUP_URL RECEIVER_LOG_FORMAT <<< "$settings"
  RECEIVER_APP_ID="${FABRICA_TELEMETRY_WEBHOOK_APP_ID:-$app_id}"
  RECEIVER_REPOS="${FABRICA_TELEMETRY_WEBHOOK_REPOS:-$repos}"
}

read_receiver_token() {
  local dir="$1"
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

read_receiver_settings() {
  read_receiver_config "$1"
  read_receiver_token "$1"
}
