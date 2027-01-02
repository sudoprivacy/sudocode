#!/usr/bin/env bash
# Exercise the real shell helpers against a private child process. The client
# fails exactly once and would succeed on a second invocation. No live grants.
set -euo pipefail
cd "$(dirname "$0")"
source ./lib.sh
work="$(mktemp -d)"
trap 'rm -f -- "$work/client" "$work/calls" "$work/error" "$work/agents/front/credential.json"; rmdir -- "$work/agents/front" "$work/agents" "$work"' EXIT
mkdir -p "$work/agents/front"
printf '%s\n' '{"server_name":"fixture"}' >"$work/agents/front/credential.json"
GRPCURL="$work/client"
cat >"$GRPCURL" <<'CLIENT'
#!/usr/bin/env bash
set -euo pipefail
log="$(dirname "$0")/calls"
[[ "${!#}" == "nexus.raft.ZoneApiService/$METHOD" ]] || exit 97
[[ "$1" == -import-path && "$3" == -proto && "$4" == raft-session-mint.proto ]] || exit 98
printf '%s\n' "$METHOD" >>"$log"
if [[ "$(wc -l <"$log")" -eq 1 ]]; then
  echo 'first process diagnostic' >&2
  exit "$FIRST"
fi
echo '{"success":true}'
CLIENT
chmod +x "$GRPCURL"
export METHOD FIRST
exercise() {
  METHOD=$1 FIRST=$2
  local expected=$3 count=$4 status=0
  : >"$work/calls"
  if [[ "$METHOD" == AllowSessionMinter ]]; then
    wait_session_minter 'https://127.0.0.1:1' "$work" front 2>"$work/error" || status=$?
  else
    mint_session_bundle 'https://127.0.0.1:1' "$work/agents/front" fixture "$work/unused" 2>"$work/error" || status=$?
    [[ ! -e "$work/unused" ]]
  fi
  [[ "$status" == "$expected" && "$(wc -l <"$work/calls")" -eq "$count" ]]
  grep -Fxq 'first process diagnostic' "$work/error"
  grep -Fxq "!! $METHOD grpcurl exited $FIRST" "$work/error"
}
exercise AllowSessionMinter 2 2 1
exercise AllowSessionMinter 139 139 1
exercise AllowSessionMinter 1 0 2
exercise AllowSessionMinter 66 0 2
exercise AllowSessionMinter 78 0 2
exercise MintSessionAgent 2 2 1
exercise MintSessionAgent 78 78 1
echo 'SESSION_MINT_PROCESS_OK fatal=2 readiness=3 mint_once=2'
