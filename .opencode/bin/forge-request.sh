# shellcheck shell=bash
# shellcheck disable=SC2034  # status and body are read by the scripts that source this
# Sourced by forge-api (GET only), forge-merge (POST) and forge-milestone (PATCH). The only place that touches fj's token.
#
#   forge_request <GET|POST|PATCH> <path under /api/v1> [json body]   sets $status and $body
#
# The Authorization header is read from a process substitution, so the token never reaches argv, a variable or an xtrace.
# fj's OAuth token lasts about an hour and fj renews it on any call: on a 401 this runs one cheap fj call with its output
# discarded, then retries once. A second 401 is an error; there is no loop.
forge_host="forge.offworld.nexus"
forge_keys="$HOME/.local/share/forgejo-cli/keys.json"
forge_tool="${forge_tool:-forge}"
status=""
body=""

forge_attempt() {
  local method=$1 path=$2 data=${3:-} resp
  local args=(-sS --path-as-is --max-time 20 -X "$method")
  # A jq failure inside the process substitution below would be invisible to set -e, so a bad store is refused here.
  jq -e --arg h "$forge_host" '.hosts[$h].token | type == "string" and length > 0' "$forge_keys" >/dev/null 2>&1 ||
    { echo "$forge_tool: cannot read the fj token store; log in with fj" >&2; exit 1; }
  if [[ -n "$data" ]]; then args+=(-H 'Content-Type: application/json' --data-binary "$data"); fi
  resp=$(curl "${args[@]}" -H @<(jq -r --arg h "$forge_host" '"Authorization: token " + .hosts[$h].token' "$forge_keys") \
    -w '\n%{http_code}' "https://$forge_host/api/v1$path")
  status=${resp##*$'\n'}
  body=${resp%$'\n'*}
}

forge_request() {
  forge_attempt "$@"
  if [[ "$status" == 401 ]]; then
    fj -H "$forge_host" issue search -r OffworldNexus/flocon >/dev/null 2>&1 </dev/null || true
    forge_attempt "$@"
    if [[ "$status" == 401 ]]; then
      echo "$forge_tool: HTTP 401 again after one token refresh; run any fj command by hand to log in again" >&2
      exit 1
    fi
  fi
}
