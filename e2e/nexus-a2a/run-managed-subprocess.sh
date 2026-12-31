#!/usr/bin/env bash
# A real managed scode process, using ACP without a terminal or PTY broker.
set -euo pipefail
cd "$(dirname "$0")"
# shellcheck source=lib.sh
. ./lib.sh

prepare_only=false
if [ "$#" -eq 1 ] && [ "$1" = --prepare-only ]; then
  prepare_only=true
elif [ "$#" -ne 0 ]; then
  echo "Usage: $0 [--prepare-only]" >&2
  exit 2
fi

RUST_DIR="${RUST_DIR:-$(cd ../../rust && pwd)}"
AUTHON_PORT="${NEXUS_A2A_MANAGED_PORT:-2145}"
AUTHON_ZONE="${NEXUS_A2A_ZONE:-sharedzone}"
ENDPOINT="https://127.0.0.1:$AUTHON_PORT"
MODEL="${NEXUS_A2A_MANAGED_MODEL:-claude-sonnet-4-6}"
MANIFEST=(--manifest-path "$RUST_DIR/Cargo.toml")
BUILD=(cargo_in_workspace build "${MANIFEST[@]}" --locked -q --bins -p rusty-sudocode-cli)
if [ "${NEXUS_A2A_MODEL_LIVE:-0}" != 1 ]; then
  BUILD+=(-p mock-anthropic-service)
fi
echo "A2A_MANAGED_CARGO_BEGIN prepare_only=$prepare_only"
"${BUILD[@]}"
echo "A2A_MANAGED_CARGO_END prepare_only=$prepare_only"
if $prepare_only; then
  exit 0
fi
MANAGED_TARGET_DIR="$(cargo_in_workspace metadata "${MANIFEST[@]}" --locked --format-version 1 --no-deps \
  | "$(python3_bin)" -c 'import json, sys; sys.stdout.write(json.load(sys.stdin)["target_directory"])')"
MANAGED_TARGET_DIR="$(shell_path "$MANAGED_TARGET_DIR")"
SCODE_BIN="$MANAGED_TARGET_DIR/debug/scode"
# Git Bash can report -x for an extensionless alias, but the native
# subprocess test canonicalizes this exact path before launch.
if [ -f "$SCODE_BIN.exe" ]; then SCODE_BIN="$SCODE_BIN.exe"; fi
[ -x "$SCODE_BIN" ] || { echo "!! no current scode executable: $SCODE_BIN" >&2; exit 1; }
if [ -z "${NEXUSD_BIN:-}" ]; then
  NEXUSD_BIN="$(bash ./fetch-daemon.sh)"
fi
AUTHON_NEXUSD_BIN="$NEXUSD_BIN"
AUTHON_DATA_DIR="$(mktemp -d "${TMPDIR:-/tmp}/scode-managed-process.XXXXXX")"
AUTHON_DAEMON_PID=
MOCK_PID=
cleanup() {
  authon_stop
  if [ -n "$MOCK_PID" ]; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
  fi
  if [ -z "${NEXUS_A2A_KEEP_WORK:-}" ]; then
    rm -rf "$AUTHON_DATA_DIR"
  else
    echo "== work dir kept: $AUTHON_DATA_DIR =="
  fi
}
trap cleanup EXIT
mkdir -p "$AUTHON_DATA_DIR/data" "$AUTHON_DATA_DIR/id"

if [ "${NEXUS_A2A_MODEL_LIVE:-0}" = 1 ]; then
  : "${NEXUS_A2A_MODEL_URL:?live acceptance requires a provider URL}"
  : "${NEXUS_A2A_MODEL_KEY:?live acceptance requires an explicit funded key}"
else
  MOCK_BIN="$MANAGED_TARGET_DIR/debug/mock-anthropic-service"
  [ -x "$MOCK_BIN" ] || MOCK_BIN="$MOCK_BIN.exe"
  "$MOCK_BIN" --bind 127.0.0.1:0 >"$AUTHON_DATA_DIR/mock.log" 2>&1 &
  MOCK_PID=$!
  for _ in $(seq 1 20); do
    grep -q '^MOCK_ANTHROPIC_BASE_URL=' "$AUTHON_DATA_DIR/mock.log" && break
    sleep 1
  done
  NEXUS_A2A_MODEL_URL="$(sed -n 's/^MOCK_ANTHROPIC_BASE_URL=//p' "$AUTHON_DATA_DIR/mock.log" | head -1 | tr -d '\r')"
  [ -n "$NEXUS_A2A_MODEL_URL" ] || { cat "$AUTHON_DATA_DIR/mock.log" >&2; exit 1; }
fi

echo "== authenticated managed-agent control plane =="
authon_boot
authon_wait_log 'Static topology applied' 45
authon_stop
FRONTDOOR_ID=managed-process-front-door
FRONTDOOR_BUNDLE="$(authon_mint "$FRONTDOOR_ID")"
# Admission authenticates the controller; normal CLI A2A needs its own
# separately minted identity on both sides of the performance comparison.
export NEXUS_A2A_NATIVE_CERT_DIR
NEXUS_A2A_NATIVE_CERT_DIR="$(authon_mint managed-measurement-worker)"
STREAM_PEER="$(authon_mint managed-stream-peer)"
authon_boot
authon_wait_log "Zone '$AUTHON_ZONE' registered" 45
authon_wait_log 'VFS data plane ready' 45
session_mint_tools_init
allowed=
for _ in $(seq 1 30); do
  if allow_session_minter "$ENDPOINT" "$AUTHON_DATA_DIR/data" "$FRONTDOOR_ID"; then
    allowed=1
    break
  fi
  sleep 2
done
[ -n "$allowed" ] || { tail -40 "$AUTHON_DATA_DIR/daemon.log" >&2; exit 1; }
SESSION_BUNDLE="$(mint_session_bundle "$ENDPOINT" "$(shell_path "$FRONTDOOR_BUNDLE")" \
  operator "$AUTHON_DATA_DIR/session-bundle")"

echo '== peer mail waits past ACP traffic without losing its durable acknowledgement =='
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p runtime --test mailbox_nexus_live \
  peer_control::live_peer_poll_waits_past_control_frames_and_preserves_acknowledgement \
  -- --ignored --exact --nocapture | tee "$AUTHON_DATA_DIR/peer-control.log"
grep -F 'test result: ok. 1 passed; 0 failed;' "$AUTHON_DATA_DIR/peer-control.log" >/dev/null

echo "== independent scode: file tools, cancel, exit and ACP recovery =="
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  NEXUS_A2A_SCODE_BIN="$(native_path "$SCODE_BIN")" \
  NEXUS_A2A_MODEL_URL="$NEXUS_A2A_MODEL_URL" NEXUS_A2A_TEST_MODEL="$MODEL" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p runtime --test mailbox_nexus_live \
  managed_subprocess::managed_scode_reads_cancels_exits_and_resumes_in_a_new_process \
  -- --ignored --exact --nocapture | tee "$AUTHON_DATA_DIR/managed-subprocess.log"
grep -F 'test result: ok. 1 passed; 0 failed;' "$AUTHON_DATA_DIR/managed-subprocess.log" >/dev/null
echo 'MANAGED SCODE PROCESS E2E OK'

echo "== one remote context: transcript, lease, workspace, mailbox and model on the daemon =="
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p engine-acp --test managed_remote_live \
  a_remote_managed_agent_keeps_every_effect_on_its_daemon \
  -- --ignored --exact --nocapture | tee "$AUTHON_DATA_DIR/managed-remote.log"
grep -F 'test result: ok. 1 passed; 0 failed;' "$AUTHON_DATA_DIR/managed-remote.log" >/dev/null
echo 'MANAGED REMOTE CONTEXT E2E OK'

echo "== a managed scode child: private bootstrap, then ACP on the daemon =="
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  NEXUS_A2A_MANAGED_STREAM_PEER="$STREAM_PEER" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p rusty-sudocode-cli --test acp_managed_child \
  a_managed_child_serves_its_sessions_on_its_daemon \
  -- --ignored --exact --nocapture | tee "$AUTHON_DATA_DIR/managed-child.log"
grep -F 'test result: ok. 1 passed; 0 failed;' "$AUTHON_DATA_DIR/managed-child.log" >/dev/null
echo 'MANAGED SCODE CHILD E2E OK'

echo '== existing terminal: managed native CLI, real file read and retirement =='
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  SCODE_TEST_BIN="$(native_path "$SCODE_BIN")" \
  NEXUS_A2A_MODEL_URL="$NEXUS_A2A_MODEL_URL" NEXUS_A2A_TEST_MODEL="$MODEL" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p rusty-sudocode-cli --test pty_managed_native_live \
  managed_cli_ -- --ignored --test-threads=1 --nocapture | tee "$AUTHON_DATA_DIR/managed-native.log"
grep -F 'test result: ok. 4 passed; 0 failed;' "$AUTHON_DATA_DIR/managed-native.log" >/dev/null
echo 'MANAGED NATIVE CLI E2E OK'

echo '== native terminal and external ACP: shared prompts, approvals and teardown =='
NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE" \
  SCODE_TEST_BIN="$(native_path "$SCODE_BIN")" \
  cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p rusty-sudocode-cli --test pty_managed_native \
  -- --ignored --skip native_host_fixture --test-threads=1 --nocapture \
  | tee "$AUTHON_DATA_DIR/managed-dual-input.log"
grep -F 'test result: ok. 13 passed; 0 failed;' "$AUTHON_DATA_DIR/managed-dual-input.log" >/dev/null
echo 'MANAGED DUAL INPUT E2E OK'

# Additional migration acceptance. This does not replace the fixed-baseline
# rendering gate. Reuse this exact authenticated daemon and session controller.
if [ -n "${NEXUS_A2A_NATIVE_BENCHMARK_DIR:-}" ]; then
  PYTHON="$(python3_bin)"
  mkdir -p "$NEXUS_A2A_NATIVE_BENCHMARK_DIR"
  cargo_in_workspace build "${MANIFEST[@]}" --locked --release -p rusty-sudocode-cli --bin scode
  cargo_in_workspace test "${MANIFEST[@]}" --locked -p scode-benchmark-drivers \
    --test benchmark_render_performance --test benchmark_hyperlinks --no-run --message-format=json \
    >"$NEXUS_A2A_NATIVE_BENCHMARK_DIR/build-drivers.jsonl"
  driver_artifact() {
    "$JQ" -ers --arg name "$1" \
      '[.[] | select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable] | unique | if length == 1 then .[0] else error("expected one compiled measurement driver") end' \
      "$NEXUS_A2A_NATIVE_BENCHMARK_DIR/build-drivers.jsonl"
  }
  export NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_TEST_CERT_DIR="$SESSION_BUNDLE"
  export NEXUS_A2A_DAEMON_PID="$AUTHON_DAEMON_PID"
  RELEASE_BIN="$MANAGED_TARGET_DIR/release/scode"
  [ -x "$RELEASE_BIN" ] || RELEASE_BIN="$RELEASE_BIN.exe"
  "$PYTHON" ./managed-comparisons.py --render-driver "$(driver_artifact benchmark_render_performance)" \
    --browser-driver "$(driver_artifact benchmark_hyperlinks)" --candidate "$RELEASE_BIN" \
    --output "$NEXUS_A2A_NATIVE_BENCHMARK_DIR"
fi

# The legacy paths above keep their original storage gate. Compare the same
# authenticated client and workspace across a restart of this scratch node.
if [ "${NEXUS_A2A_MODEL_LIVE:-0}" != 1 ]; then
  echo '== managed child: native consumption on a fresh peer stream =='
  STREAM_CHILD="$(mint_session_bundle "$ENDPOINT" "$(shell_path "$FRONTDOOR_BUNDLE")" \
    stream-operator "$AUTHON_DATA_DIR/managed-stream-bundle")"
  managed_stream_case() {
    local log="$AUTHON_DATA_DIR/$1.log"
    NEXUS_A2A_TEST_ENDPOINT="$ENDPOINT" NEXUS_A2A_MANAGED_STREAM_CHILD="$(native_path "$STREAM_CHILD")" \
      NEXUS_A2A_MANAGED_STREAM_PEER="$STREAM_PEER" \
      cargo_in_workspace test "${MANIFEST[@]}" --locked -q -p rusty-sudocode-cli --test acp_managed_child \
      "$1" -- --ignored --exact --nocapture | tee "$log"
    grep -F 'test result: ok. 1 passed; 0 failed;' "$log" >/dev/null
  }
  managed_stream_case a_managed_stream_requires_storage_activation
  authon_stop
  NEXUS_ALLOW_STORAGE_UPGRADE=true authon_boot
  authon_wait_log "Zone '$AUTHON_ZONE' registered" 45
  authon_wait_log 'VFS data plane ready' 45
  managed_stream_case a_managed_child_commits_only_its_provisioned_peer_stream
  echo 'MANAGED PEER STREAM E2E OK'
fi
