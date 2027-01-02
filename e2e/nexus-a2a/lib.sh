#!/usr/bin/env bash
# Path translation shared by the A2A harnesses.
#
# `MSYS_NO_PATHCONV=1` is required so `/agents=<zone>` reaches the daemon as
# written — Git Bash otherwise rewrites it to `C:/Program Files/Git/agents=…`
# and the daemon refuses to boot on a topology it cannot parse. The same switch
# also stops the conversion the daemon's OTHER path arguments need, and a
# Windows binary reads `/tmp/x` as `C:\tmp\x` — a different directory from this
# shell's `/tmp`.
#
# So the daemon wrote its data where the cleanup never looked: eight abandoned
# data directories and 2.2 GB in `C:\tmp` before anyone noticed, because
# nothing in the harness reads the filesystem the daemon writes to — every
# assertion goes over gRPC, and a leak is invisible from there.
#
# Translate explicitly instead. Both functions are the identity where `cygpath`
# does not exist, which is every CI runner these scripts normally run on.

# A path the daemon will resolve the same way this shell does.
native_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$1"
  else
    printf '%s' "$1"
  fi
}

# A path this shell can test and delete, from one the daemon printed.
#
# Also normalises separators: the daemon joins its own, so a printed path can
# mix the two (`/tmp/x/data\agents\name`), and a backslash is a literal
# character to this shell rather than a separator.
shell_path() {
  local p="${1//\\//}"
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -u "$p" 2>/dev/null || printf '%s' "$p"
  else
    printf '%s' "$p"
  fi
}

# Cargo discovers configuration from its working directory. Run at the Rust
# workspace so native harness builds use the same target policy as releases.
cargo_in_workspace() {
  (cd "$RUST_DIR" && cargo "$@")
}

# Windows can expose a non-working python3 app alias. Require an actual Python
# 3 interpreter before starting the batch, while keeping Unix's usual spelling.
python3_bin() {
  local candidate
  for candidate in "${PYTHON:-}" python3 python; do
    [ -n "$candidate" ] || continue
    if [ "$("$candidate" -c 'import sys; print(sys.version_info.major)' 2>/dev/null)" = 3 ]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  echo "!! Python 3 is required for mailbox fault acceptance; install it or set PYTHON to its executable" >&2
  return 1
}

# ── Auth-on bring-up, shared by every A2A harness ──────────────────────────────
#
# scode is cert-only: it dials mTLS with a minted credential and never plaintext,
# so dev exercises exactly what production does. These helpers factor out the
# bring-up run-auth-on.sh proved: boot TLS-on, mint each agent's bundle offline
# (the mint opens the data dir the daemon locks, so the daemon must be down for
# it), then restart and dial the mTLS plane.
#
# A caller sets AUTHON_DATA_DIR, AUTHON_PORT and AUTHON_ZONE, sources this, and
# uses: authon_daemon_env / authon_boot / authon_wait_log / authon_mint.

# MSYS must not rewrite `/agents=<zone>` or the daemon's path args (see top).
AUTHON_NO_CONV="MSYS_NO_PATHCONV=1"

# Tooling the session-credential helpers below need. Resolved lazily so a
# harness that never mints a session (run.sh, run-auth-on.sh) never requires
# them; run-cohost.sh calls session_mint_tools_init before its first use.
SESSION_MINT_PROTO="${SESSION_MINT_PROTO:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/raft-session-mint.proto}"
JQ="${JQ:-jq}"
GRPCURL="${GRPCURL:-}"

session_mint_tools_init() {
  command -v "$JQ" >/dev/null 2>&1 \
    || { echo "!! $JQ is required for session-credential minting" >&2; return 1; }
  [ -f "$SESSION_MINT_PROTO" ] \
    || { echo "!! no $SESSION_MINT_PROTO beside lib.sh" >&2; return 1; }
  GRPCURL="$(grpcurl_bin)" || return 1
  echo "   grpcurl: $GRPCURL"
}

# The daemon environment for an auth-on founder. TLS is ON by NEXUS_NO_TLS being
# unset; the api-key secret must match between the daemon and the offline mint or
# a minted credential authenticates as nobody.
authon_daemon_env() {
  printf '%s\n' \
    "NEXUS_DATA_DIR=$(native_path "$AUTHON_DATA_DIR/data")" \
    "NEXUS_IDENTITY_DIR=$(native_path "$AUTHON_DATA_DIR/id")" \
    "NEXUS_API_KEY_SECRET=${NEXUS_API_KEY_SECRET:-scode-e2e-secret}" \
    "NEXUS_ADVERTISE_ADDR=127.0.0.1:${AUTHON_PORT}" \
    "NEXUS_CLUSTER_INIT=$AUTHON_ZONE" \
    "NEXUS_CLUSTER_INIT_MOUNTS=/agents=$AUTHON_ZONE" \
    "RUST_LOG=${RUST_LOG:-info}"
}

# Boot the founder in the background, setting AUTHON_DAEMON_PID. Reads the daemon
# binary from AUTHON_NEXUSD_BIN.
authon_boot() {
  local env_lines
  export NEXUS_A2A_ZONE="$AUTHON_ZONE"
  AUTHON_LOG_OFFSET=0
  if [ -f "$AUTHON_DATA_DIR/daemon.log" ]; then
    AUTHON_LOG_OFFSET="$(wc -c <"$AUTHON_DATA_DIR/daemon.log")"
  fi
  mapfile -t env_lines < <(authon_daemon_env)
  env $AUTHON_NO_CONV "${env_lines[@]}" \
    "$AUTHON_NEXUSD_BIN" --bind-addr "0.0.0.0:${AUTHON_PORT}" \
    >>"$AUTHON_DATA_DIR/daemon.log" 2>&1 &
  AUTHON_DAEMON_PID=$!
}

# Stop the daemon tree owned by authon_boot, including an MSYS env wrapper.
authon_stop() {
  local signal="${1:-TERM}" native_pid
  [ -n "${AUTHON_DAEMON_PID:-}" ] || return 0
  if kill -0 "$AUTHON_DAEMON_PID" 2>/dev/null; then
    case "${OSTYPE:-}" in
      msys*|cygwin*)
        native_pid="$(ps -l -p "$AUTHON_DAEMON_PID" | awk 'NR == 2 { print $4 }')"
        [[ "$native_pid" =~ ^[0-9]+$ ]] || {
          echo "!! cannot resolve the owned daemon's Windows PID" >&2
          return 1
        }
        MSYS_NO_PATHCONV=1 taskkill.exe /PID "$native_pid" /T /F >/dev/null
        ;;
      *) kill -s "$signal" "$AUTHON_DAEMON_PID" ;;
    esac
  fi
  wait "$AUTHON_DAEMON_PID" 2>/dev/null || true
  AUTHON_DAEMON_PID=
}

# Wait on an actual boot event, retaining the same bounded observation for
# single-node and two-node harnesses. Log tails may contain enrollment tokens.
authon_wait_log_file() {
  local file="$1" needle="$2" budget="${3:-45}" offset="${4:-0}" i
  for i in $(seq 1 "$budget"); do
    if tail -c "+$((offset + 1))" "$file" 2>/dev/null \
      | grep -F -- "$needle" >/dev/null; then
      echo "   $needle (after ~${i}s)"
      return 0
    fi
    sleep 1
  done
  echo "!! daemon never logged '$needle' in $file" >&2
  tail -40 "$file" 2>/dev/null | sed -E 's/K10[^[:space:]]+/[REDACTED JOIN TOKEN]/g' >&2 || true
  return 1
}

# Wait until the current daemon generation logs a needle.
authon_wait_log() {
  authon_wait_log_file "$AUTHON_DATA_DIR/daemon.log" "$1" "${2:-45}" "$AUTHON_LOG_OFFSET"
}

# Mint a CA-signed agent bundle offline and print its directory (daemon form).
# The daemon must be stopped first: the mint opens the data dir it locks. The
# printed path is the daemon's own spelling; a Rust `File::open` reads it as-is,
# so callers hand it straight to NEXUS_A2A_TEST_CERT_DIR.
# Extra args pass through to `auth mint`.
authon_mint() {
  local agent="$1"; shift
  local env_lines bundle
  mapfile -t env_lines < <(authon_daemon_env)
  bundle="$(env $AUTHON_NO_CONV "${env_lines[@]}" RUST_LOG=error \
    "$AUTHON_NEXUSD_BIN" auth mint --subject-type agent --subject-id "$agent" \
    --name e2e --allow-existing "$@" 2>/dev/null | tail -1 | tr -d '\r')"
  [ -n "$bundle" ] || { echo "!! mint printed no bundle path for $agent" >&2; return 1; }
  local local_dir
  local_dir="$(shell_path "$bundle")"
  local f
  for f in agent.pem agent-key.pem ca.pem credential.json; do
    [ -f "$local_dir/$f" ] || { echo "!! the $agent bundle has no $f" >&2; return 1; }
  done
  printf '%s' "$bundle"
}

# Mint fresh pairs while the founder is stopped. The single-node and
# replicated journeys have exactly the same participants and assertions.
mint_stream_hosts() {
  REPL_IN="$(authon_mint "stream-repl-in")" || return 1
  REPL_OUT="$(authon_mint "stream-repl-out")" || return 1
  ACP_IN="$(authon_mint "stream-acp-in")" || return 1
  ACP_OUT="$(authon_mint "stream-acp-out")" || return 1
  STREAM_CODEX="$(authon_mint "stream-codex")" || return 1
  STREAM_CLAUDE="$(authon_mint "stream-claude")" || return 1
}

exercise_stream_hosts() {
  local endpoint="$1" stream_repl_status=0 stream_acp_status=0 stream_sdk_status=0
  # These actors have never used the legacy format. Each journey starts the
  # shipped host with its own node record and verifies progress after handoff.
  echo "== [deterministic] native REPL receives offline peer input from VFS =="
  SCODE_GLOBAL_CONFIG_DIR="$(native_path "$AUTHON_DATA_DIR/stream-repl-config")" \
    SCODE_TEST_BACKEND=mock NEXUS_A2A_TEST_ENDPOINT="$endpoint" \
    NEXUS_A2A_TEST_RECEIVER_CREDENTIAL="$REPL_IN" NEXUS_A2A_TEST_SENDER_CREDENTIAL="$REPL_OUT" \
    cargo_in_workspace test --manifest-path "$RUST_DIR/Cargo.toml" --locked -q -p rusty-sudocode-cli \
    --test pty_agent_duet live_streams_repl_consumes_offline_frame -- --ignored --exact --nocapture \
    || stream_repl_status=$?

  echo "== [deterministic] ACP peer offers after late stream credential publication =="
  SCODE_GLOBAL_CONFIG_DIR="$(native_path "$AUTHON_DATA_DIR/stream-acp-config")" \
    NEXUS_A2A_TEST_ENDPOINT="$endpoint" NEXUS_A2A_TEST_CERT_DIR="$ACP_OUT" \
    NEXUS_A2A_TEST_PENDING_CREDENTIAL="$ACP_IN" \
    cargo_in_workspace test --manifest-path "$RUST_DIR/Cargo.toml" --locked -q -p rusty-sudocode-cli \
    --test acp_integration node_binding::live_streams_acp_pending_offer_and_handoff \
    -- --ignored --exact --nocapture || stream_acp_status=$?
  echo "== [deterministic] paired ACP hosts commit only complete native input =="
  SCODE_GLOBAL_CONFIG_DIR="$(native_path "$AUTHON_DATA_DIR/stream-host-config")" \
    NEXUS_A2A_TEST_ENDPOINT="$endpoint" NEXUS_A2A_TEST_CODEX_CREDENTIAL="$STREAM_CODEX" \
    NEXUS_A2A_TEST_CLAUDE_CREDENTIAL="$STREAM_CLAUDE" \
    cargo_in_workspace test --manifest-path "$RUST_DIR/Cargo.toml" --locked -q -p rusty-sudocode-cli \
    --test acp_integration node_binding::live_streams_host_consumption \
    -- --ignored --exact --nocapture || stream_sdk_status=$?
  if (( stream_repl_status || stream_acp_status || stream_sdk_status )); then
    echo "stream host failures (REPL=$stream_repl_status, ACP=$stream_acp_status, SDK=$stream_sdk_status)" >&2
    return 1
  fi
}

# ── session credentials ─────────────────────────────────────────────────
# v0.8.5's agent control plane takes `managed_agent.start_session_v1` from a
# SESSION credential only: an agent cert is a pure identity (the mint refuses
# `--zone` for one, and the zone check would refuse it anyway), and a user or
# service key is turned away outright. The legitimate shape is the front door
# nexus-vfs's own e2e drives — an allow-listed agent that mints a per-session
# identity bound to a person. The harness drives the same two raft gRPCs with
# grpcurl, because the Rust tests must not link the tonic/protoc tree (the
# workspace's plain `cargo test` has no protoc).

# A usable grpcurl: PATH, a previously downloaded copy, or a fresh download.
# Nothing is installed system-wide; the cache lives under TMPDIR.
grpcurl_bin() {
  if command -v grpcurl >/dev/null 2>&1; then command -v grpcurl; return; fi
  local exe=""
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) exe=".exe" ;;
  esac
  local version="1.9.4" os suffix
  # Keep downloads versioned so an older cached client cannot survive an update.
  local cache="${GRPCURL_CACHE:-${TMPDIR:-/tmp}/scode-grpcurl}/${version}/grpcurl${exe}"
  local legacy_zip="$cache.dl.zip"
  # Older Windows extraction could leave both a partial executable and its ZIP.
  if [ -x "$cache" ] && { [ "$exe" != .exe ] || [ ! -e "$legacy_zip" ]; }; then
    printf '%s' "$cache"
    return
  fi
  case "$(uname -s)" in
    Linux) os=linux; suffix=tar.gz ;;
    Darwin) os=osx; suffix=tar.gz ;;
    MINGW*|MSYS*|CYGWIN*) os=windows; suffix=zip ;;
    *) echo "!! no grpcurl and no prebuilt binary for $(uname -s) — install grpcurl and retry" >&2; return 1 ;;
  esac
  local arch
  case "$(uname -m)" in
    aarch64|arm64) arch=arm64 ;;
    *) arch=x86_64 ;;
  esac
  mkdir -p "$(dirname "$cache")" || return 1
  local url="https://github.com/fullstorydev/grpcurl/releases/download/v${version}/grpcurl_${version}_${os}_${arch}.${suffix}"
  if [ "$suffix" = zip ]; then
    # Git Bash's own tar is GNU tar, which reads no zip. Windows ships bsdtar,
    # which does. Keep partial downloads and extractions out of the shared cache.
    (
      stage="$(mktemp -d "$cache.tmp.XXXXXXXX")" || exit 1
      trap 'rm -f -- "$stage/download.zip" "$stage/grpcurl.exe"; rmdir -- "$stage"' EXIT
      curl -fsSL --retry 3 -o "$stage/download.zip" "$url" || { echo "!! could not fetch $url" >&2; exit 1; }
      "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -xf "$(cygpath -w "$stage/download.zip")" \
        -C "$(cygpath -w "$stage")" grpcurl.exe \
        || { echo "!! could not unzip $url" >&2; exit 1; }
      [ -f "$stage/grpcurl.exe" ] && [ ! -L "$stage/grpcurl.exe" ] &&
        chmod +x "$stage/grpcurl.exe" && mv -f -- "$stage/grpcurl.exe" "$cache" || exit 1
      rm -f -- "$legacy_zip"
    ) || return 1
  else
    local download="$cache.dl.$suffix"
    curl -fsSL --retry 3 -o "$download" "$url" || { echo "!! could not fetch $url" >&2; return 1; }
    tar -xzf "$download" -C "$(dirname "$cache")" grpcurl && rm -f "$download"
  fi
  chmod +x "$cache"
  printf '%s' "$cache"
}

# Keep the client's real exit status. Its stdout can contain a session
# credential, so diagnostics only name the method and the status.
session_mint_rpc() {
  local method="$1" status
  shift
  "$GRPCURL" -import-path "$(dirname "$SESSION_MINT_PROTO")" -proto raft-session-mint.proto \
    "$@" "nexus.raft.ZoneApiService/$method" || {
      status=$?
      echo "!! $method grpcurl exited $status" >&2
      return "$status"
    }
}

# Add `agent_id` to the daemon's session-mint allow-list, as the node itself
# (the operator path: the node cert the data dir already holds).
allow_session_minter() {
  local endpoint="$1" data_dir="$2" agent_id="$3"
  local resp
  resp="$(session_mint_rpc AllowSessionMinter \
    -cacert "$data_dir/tls/ca.pem" \
    -cert "$data_dir/tls/node.pem" -key "$data_dir/tls/node-key.pem" \
    -servername "$("$JQ" -r .server_name "$data_dir/agents/$agent_id/credential.json")" \
    -d "{\"agentId\": \"$agent_id\"}" \
    "${endpoint#https://}")" || return $?
  "$JQ" -e '.success == true' >/dev/null <<<"$resp" \
    || { echo "!! AllowSessionMinter refused: $resp" >&2; return 1; }
}

# The gRPC listener can lag zone registration. Only the idempotent allow-list
# operation has a startup loop. grpcurl uses 1 for dial failures and 64 plus
# the gRPC status for RPC errors. A local failure such as exit 2 or a signal
# must survive the loop, even if another process would have succeeded.
wait_session_minter() {
  local attempt status
  for ((attempt=1; attempt<=30; attempt++)); do
    if allow_session_minter "$@"; then return 0; else status=$?; fi
    if ((status != 1 && (status < 65 || status > 80))); then return "$status"; fi
    sleep 2
  done
  return "$status"
}

# Mint a session credential through the (already allow-listed) front-door
# bundle and write it as a bundle directory the Rust tests can dial with.
# `out_dir` must not exist yet; the bundle shape mirrors `authon_mint`'s.
mint_session_bundle() {
  local endpoint="$1" frontdoor="$2" owner="$3" out_dir="$4"
  local resp subject server_name
  resp="$(session_mint_rpc MintSessionAgent \
    -cacert "$frontdoor/ca.pem" \
    -cert "$frontdoor/agent.pem" -key "$frontdoor/agent-key.pem" \
    -servername "$("$JQ" -r .server_name "$frontdoor/credential.json")" \
    -d "{\"ownerId\": \"$owner\", \"validitySecs\": 86400}" \
    "${endpoint#https://}")" || return $?
  "$JQ" -e '.success == true' >/dev/null <<<"$resp" \
    || { echo "!! MintSessionAgent refused" >&2; return 1; }
  mkdir -p "$out_dir" || return 1
  # Native jq on Windows otherwise writes CRLF into the decoder. Even a
  # partial decode must stop before the credential manifest is published.
  subject="$("$JQ" -ej .subjectId <<<"$resp")" || return 1
  server_name="$("$JQ" -ej .server_name "$frontdoor/credential.json")" || return 1
  local field file
  for field in agentCertPem agentKeyPem caPem; do
    case "$field" in
      agentCertPem) file=agent.pem ;;
      agentKeyPem) file=agent-key.pem ;;
      caPem) file=ca.pem ;;
    esac
    "$JQ" -ej ".${field} | strings | select(length > 0)" <<<"$resp" | base64 -d >"$out_dir/$file" || return 1
    [ -s "$out_dir/$file" ] || return 1
  done
  "$JQ" -n --arg agent "$subject" --arg server "$server_name" \
    '{version:1,agent:$agent,server_name:$server,ca:"ca.pem",cert:"agent.pem",key:"agent-key.pem"}' \
    >"$out_dir/credential.json" || return 1
  printf '%s' "$out_dir"
}
