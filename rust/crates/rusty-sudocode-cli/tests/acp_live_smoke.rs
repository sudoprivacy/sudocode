//! Live API smoke tests that verify real backends accept our ACP payloads.
//!
//! These tests are gated on the `PROXY_AUTH_TOKEN` environment variable (a
//! sudorouter API key; `PROXY_BASE_URL` selects the endpoint). When the token
//! is absent or empty the tests return early. Invoke the shared `acp` scenario
//! in `.github/scripts/live_model_acceptance.py` explicitly with local credentials,
//! or through the authorized on-demand/release workflow. Ordinary PR, queue and
//! main-push checks do not run paid provider tests.
//! Set `SCODE_LIVE_MODEL` to run them against a different available model; it
//! defaults to `sonnet` for compatibility with existing live runs.
//!
//! Runs on Windows too, for the same reason as `acp_integration.rs`: the ACP
//! stdio handshake was never Windows-incompatible — `env_clear()` was dropping
//! `SystemRoot` and killing the child's winsock init. See
//! `common/isolated_env.rs`.

#[path = "common/mod.rs"]
mod common;
#[path = "common/isolated_env.rs"]
mod isolated_env;

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const RECV_TIMEOUT: Duration = Duration::from_mins(2);
const SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Fail with the real cause when the provider answered with a credential rejection
/// instead of a model reply.
///
/// These assertions are about model BEHAVIOUR, and a rejected credential arrives in
/// the same place a reply would: the provider returns its refusal as the assistant's
/// text, so `expected 'pong' … but got: "认证失败…"` reads as "the model gave a wrong
/// answer". On main that misfiled the same failure for days while the actual fix was
/// to rotate a secret.
///
/// Prose matching is the weak part and it is deliberate: the refusal comes back as
/// the answer, so there is no status code or error object to read. The markers stay
/// narrow, and a miss only means the old, vaguer message — this can mislabel nothing
/// that was not already unlabelled.
fn fail_clearly_if_the_credential_was_rejected(text: &str) {
    const MARKERS: [&str; 5] = [
        "认证失败",
        "authentication failed",
        "invalid api key",
        "invalid_api_key",
        "unauthorized",
    ];
    let lowered = text.to_lowercase();
    assert!(
        !MARKERS.iter().any(|m| lowered.contains(m)),
        "the provider rejected this run's credential — it answered with an \
         authentication failure instead of a model reply, so this is NOT a \
         model-behaviour failure. Rotate the live API credential this job uses. \
         The provider said: {text:?}"
    );
}

// ---------------------------------------------------------------------------
// Token guard
// ---------------------------------------------------------------------------

/// The proxy-mode credential (a sudorouter API key). `PROXY_BASE_URL` picks
/// the endpoint; see the module gating note. Absent/empty -> tests early-pass.
fn proxy_token() -> Option<String> {
    std::env::var("PROXY_AUTH_TOKEN")
        .ok()
        .filter(|k| !k.is_empty())
}

// ---------------------------------------------------------------------------
// Workspace setup
// ---------------------------------------------------------------------------

struct TestWorkspace {
    root: PathBuf,
    config_home: PathBuf,
    home: PathBuf,
}

impl TestWorkspace {
    fn new(label: &str) -> Self {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_millis();
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "scode-live-{label}-{}-{millis}-{counter}",
            std::process::id()
        ));
        Self {
            config_home: root.join("config-home"),
            home: root.join("home"),
            root,
        }
    }

    fn create(&self) {
        fs::create_dir_all(&self.root).expect("workspace root should exist");
        fs::create_dir_all(&self.config_home).expect("config home should exist");
        fs::create_dir_all(&self.home).expect("home should exist");
    }

    /// Write sudocode.json for proxy auth against sudorouter: the sample
    /// config carries placeholder proxy credentials, so substitute the real
    /// key from `PROXY_AUTH_TOKEN` and the live New-API endpoint. Proxy-mode
    /// auth reads the profile from config (not env), so the key has to land
    /// in the file, not just the process environment.
    fn write_sudocode_json(&self) {
        let token = proxy_token().expect("PROXY_AUTH_TOKEN gates these tests");
        let config = runtime::SAMPLE_SUDOCODE_JSON
            .replace("<YOUR_SUDOROUTER_API_KEY>", &token)
            .replace(
                "https://hk.sudorouter.ai/v1",
                &std::env::var("PROXY_BASE_URL")
                    .unwrap_or_else(|_| "https://api.sudorouter.ai/v1".to_string()),
            );
        fs::write(self.config_home.join("sudocode.json"), config)
            .expect("test sudocode.json should be written");
    }

    fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// ---------------------------------------------------------------------------
// Transport abstraction (mirrored from acp_integration.rs)
// ---------------------------------------------------------------------------

enum Transport {
    Stdio {
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: BufReader<tokio::process::ChildStdout>,
    },
    WebSocket {
        child: Child,
        ws_stream: Box<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
    },
}

struct AcpTestClient {
    transport: Transport,
    next_id: u64,
}

impl AcpTestClient {
    async fn send_request(&mut self, method: &str, params: Value) -> (Vec<Value>, Value) {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        self.send_raw(&request).await;

        let mut notifications = Vec::new();
        loop {
            let msg = self.recv().await;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return (notifications, msg);
            }
            notifications.push(msg);
        }
    }

    async fn send_raw(&mut self, value: &Value) {
        match &mut self.transport {
            Transport::Stdio { stdin, .. } => {
                let mut line = serde_json::to_string(value).expect("serialize json");
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .expect("write to stdin");
                stdin.flush().await.expect("flush stdin");
            }
            Transport::WebSocket { ws_stream, .. } => {
                let text = serde_json::to_string(value).expect("serialize json");
                ws_stream
                    .send(Message::Text(text.into()))
                    .await
                    .expect("send ws message");
            }
        }
    }

    async fn recv(&mut self) -> Value {
        timeout(RECV_TIMEOUT, self.recv_inner())
            .await
            .expect("recv timed out after 120s")
    }

    async fn recv_inner(&mut self) -> Value {
        match &mut self.transport {
            Transport::Stdio { stdout, .. } => {
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = stdout.read_line(&mut line).await.expect("read from stdout");
                    assert!(n != 0, "stdio stdout closed unexpectedly");
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                        return val;
                    }
                }
            }
            Transport::WebSocket { ws_stream, .. } => loop {
                let msg = ws_stream
                    .next()
                    .await
                    .expect("ws stream ended unexpectedly")
                    .expect("ws read error");
                match msg {
                    Message::Text(text) => {
                        return serde_json::from_str(&text).expect("parse ws json");
                    }
                    Message::Close(_) => panic!("ws closed unexpectedly"),
                    _ => {}
                }
            },
        }
    }

    async fn shutdown(self) {
        match self.transport {
            Transport::Stdio { mut child, .. } => {
                let _ = child.kill().await;
            }
            Transport::WebSocket {
                mut child,
                ws_stream,
                ..
            } => {
                drop(ws_stream);
                let _ = child.kill().await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Transport constructors
// ---------------------------------------------------------------------------

fn base_command(workspace: &TestWorkspace, token: &str) -> Command {
    base_command_with_mode(workspace, token, "read-only")
}

fn base_command_with_mode(
    workspace: &TestWorkspace,
    token: &str,
    permission_mode: &str,
) -> Command {
    let mut cmd = Command::new(common::scode_bin());
    cmd.current_dir(&workspace.root)
        .env_clear()
        .env("SUDO_CODE_CONFIG_HOME", &workspace.config_home)
        .env("HOME", &workspace.home)
        .env("NO_COLOR", "1");
    // Proxy-mode credentials live in the session's sudocode.json (written by
    // TestWorkspace::write_sudocode_json), not the environment; `token` is
    // still threaded so the guard's early-return covers every spawn.
    let _ = token;
    for (key, value) in isolated_env::inherited_env() {
        cmd.env(key, value);
    }
    if let Some(path) = std::env::var_os("SCODE_LOG_PATH") {
        cmd.env("SCODE_LOG_BODIES", "1").env("SCODE_LOG_PATH", path);
    }
    // The live job's stream budget must survive environment isolation; otherwise
    // the default 300s budget outlives the harness's 120s receive bound.
    if let Some(budget) = std::env::var_os("SUDOCODE_API_READ_TIMEOUT") {
        cmd.env("SUDOCODE_API_READ_TIMEOUT", budget);
    }
    cmd.args([
        "--auth",
        "proxy",
        "--model",
        &common::live_model(),
        "--permission-mode",
        permission_mode,
    ]);
    cmd
}

fn spawn_stdio_client(workspace: &TestWorkspace, token: &str) -> AcpTestClient {
    spawn_stdio_client_with_mode(workspace, token, "read-only")
}

fn spawn_stdio_client_with_mode(
    workspace: &TestWorkspace,
    token: &str,
    permission_mode: &str,
) -> AcpTestClient {
    let mut cmd = base_command_with_mode(workspace, token, permission_mode);
    cmd.arg("acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn scode acp stdio");
    let stdin = child.stdin.take().expect("stdin should be piped");
    let stdout = child.stdout.take().expect("stdout should be piped");

    AcpTestClient {
        transport: Transport::Stdio {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        },
        next_id: 1,
    }
}

async fn spawn_ws_client(workspace: &TestWorkspace, token: &str) -> AcpTestClient {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind free port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);

    let mut cmd = base_command(workspace, token);
    cmd.args(["acp", "serve", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn scode acp serve");

    let stderr = child.stderr.take().expect("stderr should be piped");
    let mut stderr_reader = BufReader::new(stderr);
    timeout(SERVER_STARTUP_TIMEOUT, async {
        let mut line = String::new();
        loop {
            line.clear();
            let n = stderr_reader
                .read_line(&mut line)
                .await
                .expect("read stderr");
            assert!(n != 0, "stderr closed before server ready");
            if line.contains("[acp-ws] listening on") {
                break;
            }
        }
    })
    .await
    .expect("ws server should be ready within timeout");

    tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            match stderr_reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                _ => {}
            }
        }
    });

    let url = format!("ws://127.0.0.1:{port}/ws");
    let (ws_stream, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("ws connect");

    AcpTestClient {
        transport: Transport::WebSocket {
            child,
            ws_stream: Box::new(ws_stream),
        },
        next_id: 1,
    }
}

// ---------------------------------------------------------------------------
// Scenarios (live API — minimal)
// ---------------------------------------------------------------------------

async fn scenario_initialize(client: &mut AcpTestClient) {
    let (notifs, resp) = client
        .send_request("initialize", json!({ "protocolVersion": 1 }))
        .await;

    assert!(
        notifs.is_empty(),
        "initialize should not produce notifications"
    );
    let result = &resp["result"];
    assert!(
        result.get("protocolVersion").is_some(),
        "response should include protocolVersion"
    );
    assert_eq!(result["agentInfo"]["name"], "scode");
}

async fn scenario_session_new(client: &mut AcpTestClient, cwd: &std::path::Path) -> String {
    let (notifs, resp) = client
        .send_request(
            "session/new",
            json!({
                "cwd": cwd.to_string_lossy().to_string(),
                "mcpServers": []
            }),
        )
        .await;

    assert!(
        notifs.is_empty(),
        "session/new should not produce notifications"
    );
    let session_id = resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId should be a string");
    assert!(!session_id.is_empty(), "sessionId should not be empty");
    session_id.to_string()
}

async fn scenario_session_prompt(client: &mut AcpTestClient, session_id: &str) {
    let (notifs, resp) = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "Respond with exactly: pong" }]
            }),
        )
        .await;

    // When the API token is invalid or expired the prompt completes
    // instantly with zero notifications — fail loudly so we notice.
    assert!(
        !notifs.is_empty(),
        "prompt produced no notifications — auth/API failure. \
         Check PROXY_AUTH_TOKEN is valid."
    );

    // Every notification should be a session/update.
    for n in &notifs {
        assert_eq!(
            n["method"], "session/update",
            "unexpected notification method: {}",
            n["method"]
        );
    }

    // Collect text deltas from agent_message_chunk notifications.
    let response_text: String = notifs
        .iter()
        .filter_map(|n| {
            let update = &n["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                update["content"]["text"].as_str().map(String::from)
            } else {
                None
            }
        })
        .collect();
    fail_clearly_if_the_credential_was_rejected(&response_text);
    assert!(
        response_text.to_lowercase().contains("pong"),
        "expected 'pong' in model response but got: {response_text:?}"
    );

    let result = &resp["result"];
    assert_eq!(
        result["stopReason"], "end_turn",
        "prompt response stopReason should be end_turn"
    );
    assert!(
        result.get("usage").is_some(),
        "prompt response should include usage; full response: {resp}"
    );
}

/// Wait for one background subagent to finish and return what it produced.
///
/// Polls because there is no notification to wait on: the turn that spawned the
/// agent has already ended, and the agent writes its terminal state from its own
/// thread. The manifest reaching a terminal `status` IS the completion signal —
/// the same file `pid_output` reads — so this observes the runtime rather than
/// guessing a duration.
///
/// Returns a description either way. A timeout or an unreadable manifest is left
/// to the caller's assertion to report, together with the other two agents, so
/// one slow agent does not hide what the others did.
async fn await_agent_result(manifest_file: &str, budget: Duration) -> String {
    let deadline = tokio::time::Instant::now() + budget;
    let mut last = String::from("manifest never became readable");
    while tokio::time::Instant::now() < deadline {
        match fs::read_to_string(manifest_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        {
            Some(manifest) => {
                let status = manifest["status"].as_str().unwrap_or("").to_string();
                // `completed_at` is set in the same write as the terminal status,
                // so either marks the end of the run.
                if status == "completed" || status == "failed" {
                    return format!(
                        "{status}: {}",
                        manifest["result"]
                            .as_str()
                            .unwrap_or("<no result recorded>")
                    );
                }
                last = format!("still {status}");
            }
            None => last = String::from("manifest unreadable"),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    format!("timed out after {budget:?} ({last})")
}

async fn scenario_subagent_calculations(client: &mut AcpTestClient, session_id: &str) {
    let prompt = subagent_calculation_prompt();
    let (notifs, resp) = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": prompt }]
            }),
        )
        .await;

    assert!(
        !notifs.is_empty(),
        "subagent prompt produced no notifications — auth/API failure. \
         Check PROXY_AUTH_TOKEN is valid."
    );

    // Count Agent/agent_spawn tool_call starts (status == "in_progress").
    let agent_starts: Vec<_> = notifs
        .iter()
        .filter(|n| {
            let update = &n["params"]["update"];
            let title = update["title"].as_str().unwrap_or("");
            update["sessionUpdate"] == "tool_call"
                && (title == "Agent" || title == "agent_spawn")
                && update["status"] == "in_progress"
        })
        .collect();

    // Extract completed tool_call_update notifications.
    let completed_updates: Vec<_> = notifs
        .iter()
        .filter(|n| {
            let update = &n["params"]["update"];
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
        })
        .collect();

    // The manifest each spawn created.
    //
    // `agent_spawn` is a BACKGROUND spawn: it answers with a pid and
    // `status: "running"`, never with the subagent's reply, so the reply is not
    // in this notification and cannot be. The manifest is where the runtime
    // records it when the subagent finishes — see `persist_agent_terminal_state`
    // in the tools crate, which sets `status`, `completed_at` and `result`.
    let spawn_manifests: Vec<String> = completed_updates
        .iter()
        .filter_map(|n| {
            n["params"]["update"]["rawOutput"]["manifestFile"]
                .as_str()
                .map(String::from)
        })
        .collect();

    // Count failed tool_call_update notifications for diagnostics.
    let failed_updates: Vec<_> = notifs
        .iter()
        .filter(|n| {
            let update = &n["params"]["update"];
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "failed"
        })
        .collect();

    report_subagent_notifications(
        &notifs,
        &agent_starts,
        &completed_updates,
        &failed_updates,
        &spawn_manifests,
    );

    // Collect the model's text output for fallback verification.
    let text_output: String = notifs
        .iter()
        .filter_map(|n| {
            let update = &n["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                update["content"]["text"].as_str().map(String::from)
            } else {
                None
            }
        })
        .collect();

    fail_clearly_if_the_credential_was_rejected(&text_output);
    assert_eq!(
        agent_starts.len(),
        3,
        "expected exactly 3 Agent tool_call starts, got {}; provider reply: {text_output}",
        agent_starts.len()
    );
    assert!(
        failed_updates.is_empty(),
        "subagent workflow contains failed tools"
    );
    assert_eq!(
        spawn_manifests.len(),
        3,
        "each spawn must report the manifest that will carry its result, got {spawn_manifests:?}"
    );

    // Read the answers off the manifests the runtime wrote, not out of the
    // orchestrator's reply.
    //
    // This used to assert `rawOutput.result` on a completed tool_call_update,
    // which is only ever populated by a `pid_output` call — so it asserted
    // that the MODEL chose to collect. It stopped choosing to once
    // `pid_output` became a deferred tool: it spawns the three agents, finds
    // `pid_output` through ToolSearch, then satisfies the prompt's
    // "output the JSON" by doing the arithmetic itself (101 + 102 is not a
    // calculation a model needs an agent for). Identical counts on five
    // consecutive main runs — a deterministic shortcut, not a flake.
    //
    // What this test exists to prove is that the subagent pipeline runs over
    // ACP: three agents really started, really executed, and really produced
    // their answers. The manifests are that fact, and they hold it however
    // the orchestrator decides to narrate the turn.
    // Concurrently, on one shared budget: the three agents run in parallel,
    // so waiting for them in series would bill their latencies end to end.
    let results = futures_util::future::join_all(
        spawn_manifests
            .iter()
            .map(|m| await_agent_result(m, Duration::from_secs(90))),
    )
    .await;
    let joined = results.join(" | ");
    for expected in ["203", "403", "603"] {
        assert!(
            joined.contains(expected),
            "no subagent produced {expected}; manifests said: {joined}"
        );
    }

    // Print the whole response, not just the field: a JSON-RPC error carries no
    // `result` at all, so `result["stopReason"]` reads Null for "the turn ended
    // some other way" and for "the turn failed and told us why" alike. The first
    // time this assertion ever ran it reported `left: Null`, which narrowed
    // nothing.
    assert_subagent_turn_response(&resp);
}

// ---------------------------------------------------------------------------
// Scenario runner
// ---------------------------------------------------------------------------

async fn run_live_scenarios(client: &mut AcpTestClient, workspace: &TestWorkspace) {
    scenario_initialize(client).await;
    let session_id = scenario_session_new(client, &workspace.root).await;
    scenario_session_prompt(client, &session_id).await;
    verify_session_model_in_jsonl(workspace);
}

/// After a prompt completes, find the persisted session JSONL and verify
/// that assistant messages carry a `model` field.
fn verify_session_model_in_jsonl(workspace: &TestWorkspace) {
    let sessions_dir = workspace.root.join(".scode").join("sessions");
    if !sessions_dir.exists() {
        eprintln!("WARN: session directory does not exist, skipping JSONL model check");
        return;
    }

    let Some(jsonl_path) = find_jsonl_file(&sessions_dir) else {
        eprintln!("WARN: no session .jsonl file found, skipping model check");
        return;
    };

    let contents = fs::read_to_string(&jsonl_path).expect("should read session jsonl");

    let mut found_assistant = false;
    for line in contents.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record["type"] != "message" {
            continue;
        }
        let msg = &record["message"];
        if msg["role"] != "assistant" {
            continue;
        }
        found_assistant = true;
        let model = msg.get("model").and_then(Value::as_str);
        assert!(
            model.is_some_and(|m| !m.is_empty()),
            "assistant message in session JSONL should have a non-empty model field, \
             but got: {model:?}"
        );
        eprintln!(
            "session JSONL: assistant message model = {:?}",
            model.unwrap()
        );
    }
    assert!(
        found_assistant,
        "session JSONL should contain at least one assistant message"
    );
}

async fn run_subagent_scenarios(client: &mut AcpTestClient, workspace: &TestWorkspace) {
    scenario_initialize(client).await;
    let session_id = scenario_session_new(client, &workspace.root).await;
    scenario_subagent_calculations(client, &session_id).await;
    let session = runtime::SessionStore::from_cwd(&workspace.root)
        .expect("subagent test session store")
        .load_session("latest")
        .expect("subagent test must persist its transcript")
        .session;
    let mut spawns = 0;
    for block in session
        .messages()
        .iter()
        .flat_map(|message| &message.blocks)
    {
        if let runtime::ContentBlock::ToolUse { name, input, .. } = block {
            if matches!(name.as_str(), "Agent" | "agent_spawn") {
                let args: Value = serde_json::from_str(input).expect("agent tool arguments");
                assert!(
                    args.get("auth_mode").is_none_or(Value::is_null),
                    "auth inheritance requires an omitted or null auth_mode, got {:?}",
                    args.get("auth_mode")
                );
                spawns += 1;
            }
        }
    }
    assert_eq!(spawns, 3, "must inspect every persisted Agent call");
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

async fn prompt_with_host_context(
    client: &mut AcpTestClient,
    session: &str,
    prompt: &str,
    snapshot: Option<&str>,
) -> (String, usize) {
    let id = client.next_id;
    client.next_id += 1;
    client
        .send_raw(&json!({
            "jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": session, "prompt": [{"type": "text", "text": prompt}]},
        }))
        .await;
    let mut text = String::new();
    let mut requests = 0;
    loop {
        let message = client.recv().await;
        if message["method"] == "_sudocode/session/host_context" {
            assert_eq!(message["params"]["sessionId"], session);
            let snapshot = snapshot.expect("management commands must not refresh host context");
            requests += 1;
            client
                .send_raw(&json!({
                    "jsonrpc": "2.0", "id": message["id"],
                    "result": {"appendSystemPrompt": snapshot},
                }))
                .await;
        } else if message.get("id").and_then(Value::as_u64) == Some(id) {
            assert!(message.get("error").is_none(), "{message}");
            fail_clearly_if_the_credential_was_rejected(&text);
            return (text.trim().to_string(), requests);
        } else {
            assert_ne!(
                message["method"], "session/request_permission",
                "read-only context lookup must not need a tool"
            );
            let update = &message["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(update["content"]["text"].as_str().unwrap_or_default());
            }
        }
    }
}

#[tokio::test]
async fn live_host_context_survives_revision_compaction_and_resume() {
    let Some(token) = proxy_token() else {
        eprintln!("SKIP live host context: PROXY_AUTH_TOKEN is not configured");
        return;
    };
    let workspace = TestWorkspace::new("live-host-context");
    workspace.create();
    workspace.write_sudocode_json();
    let mut client = spawn_stdio_client(&workspace, &token);
    let outcome = std::panic::AssertUnwindSafe(async {
        scenario_initialize(&mut client).await;
        let (_, response) = client
            .send_request("session/new", json!({
                "cwd": workspace.root.to_string_lossy(), "mcpServers": [],
                "_meta": {"sudocode": {"hostContext": {"version": 1}, "appendSystemPrompt": "STALE_HOST_SEED"}},
            }))
            .await;
        assert!(response.get("error").is_none(), "{response}");
        let session = response["result"]["sessionId"].as_str().unwrap().to_string();
        let nonce = format!("{}-{}", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed));
        let snapshots: Vec<_> = ['A', 'B', 'C'].iter().map(|revision| format!(
            "Authorized project: host-context-live\nModel revision: {revision}\nObject: SalesOrder\ncurrent_marker: CONTEXT_{revision}_{nonce}"
        )).collect();
        let prompt = "Read the current host-provided model context and reply with exactly its current_marker value. No tools, explanation or formatting.";
        for (index, revision) in ['A', 'B', 'B'].iter().enumerate() {
            let mut input = prompt.to_string();
            if index < 2 {
                // A balanced history makes the unchanged 20% recent-token
                // floor compatible with the existing 50% compaction target.
                input.push_str("\n\nHistorical fixture background; the host snapshot remains current:\n");
                for note in 0..if index == 0 { 160 } else { 80 } {
                    use std::fmt::Write as _;
                    writeln!(input, "Historical review note {note:03}: source records remain read-only; check stable SalesOrder and Customer identities, declared date fields, row grain, and unresolved business meanings.").unwrap();
                }
            }
            let (answer, requests) = prompt_with_host_context(&mut client, &session, &input, Some(&snapshots[usize::from(*revision == 'B')])).await;
            assert_eq!(requests, 1);
            assert_eq!(answer, format!("CONTEXT_{revision}_{nonce}"));
        }
        let path = find_jsonl_file(&workspace.root.join(".scode/sessions")).expect("persisted live session");
        let before = runtime::Session::load_from_path(&path).unwrap();
        let (_, requests) = prompt_with_host_context(&mut client, &session, "/compact", None).await;
        assert_eq!(requests, 0);
        let compacted = runtime::Session::load_from_path(&path).unwrap();
        assert!(compacted.compaction.as_ref().is_some_and(|report| report.removed_message_count > 0));
        assert!(compacted.messages().len() < before.messages().len());
        assert_eq!(compacted.messages().iter().rev().find_map(runtime::ConversationMessage::host_context_text), Some(snapshots[1].as_str()));
        let (answer, requests) = prompt_with_host_context(&mut client, &session, prompt, Some(&snapshots[1])).await;
        assert_eq!(requests, 1);
        assert_eq!(answer, format!("CONTEXT_B_{nonce}"));
        let (_, loaded) = client.send_request("session/load", json!({
            "sessionId": session, "cwd": workspace.root.to_string_lossy(), "mcpServers": [],
            "_meta": {"sudocode": {"hostContext": {"version": 1}, "appendSystemPrompt": "STALE_RESUMED_HOST_SEED"}},
        })).await;
        assert!(loaded.get("error").is_none(), "{loaded}");
        let (answer, requests) = prompt_with_host_context(&mut client, &session, prompt, Some(&snapshots[2])).await;
        assert_eq!(requests, 1);
        assert_eq!(answer, format!("CONTEXT_C_{nonce}"));
    }).catch_unwind().await;
    client.shutdown().await;
    workspace.cleanup();
    assert!(
        !workspace.root.exists(),
        "remove private live credentials and history"
    );
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn live_anthropic_smoke_stdio() {
    let Some(token) = proxy_token() else {
        return;
    };

    let workspace = TestWorkspace::new("live-stdio");
    workspace.create();
    workspace.write_sudocode_json();

    let mut client = spawn_stdio_client(&workspace, &token);
    run_live_scenarios(&mut client, &workspace).await;
    client.shutdown().await;
    workspace.cleanup();
}

/// A real model must read the summary, send it back, and preserve its record.
/// A steering message with a summary, from `from` to `to`.
fn summary_message(
    from: &str,
    to: &str,
    body: &str,
    summary: &str,
) -> runtime::agent_mailbox::MailboxEnvelope {
    runtime::agent_mailbox::MailboxEnvelope {
        send_id: None,
        delivery: runtime::turn_input::InputDelivery::Steer,
        from: from.into(),
        to: to.into(),
        body: body.into(),
        summary: Some(summary.into()),
        timestamp: 0,
        color: None,
        kind: runtime::agent_mailbox::kinds::MESSAGE.into(),
        request_id: None,
    }
}

#[tokio::test]
async fn live_peer_summary_reaches_model_client_and_saved_session() {
    const SUMMARY: &str = "ACP-SUMMARY-REAL-104729";
    const PEER: &str = "acp-summary-peer";
    // Keep the sentinel only in envelope metadata, while naming exactly which
    // received field belongs in the tool argument rather than asking for prose.
    const BODY: &str = concat!(
        "Read the summary attribute in this message's opening XML tag. ",
        "Use send to reply to this message's sender. Set the message argument ",
        "to exactly that attribute's value, without quotes, instructions, ",
        "extra whitespace, or any other text. Then say ACP-SUMMARY-COMPLETE. ",
        "Do not write files or run shell commands."
    );
    let Some(token) = proxy_token() else {
        return;
    };
    let workspace = TestWorkspace::new("live-peer-summary");
    workspace.create();
    workspace.write_sudocode_json();
    let mut client = spawn_stdio_client_with_mode(&workspace, &token, "danger-full-access");
    scenario_initialize(&mut client).await;
    let (_, created) = client
        .send_request(
            "session/new",
            json!({
                "cwd": workspace.root.to_string_lossy(), "mcpServers": []
            }),
        )
        .await;
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("session created");
    let agent = created["result"]["_meta"]["sudocode"]["peer"]["agent"]
        .as_str()
        .expect("session exposes its peer identity");
    let peer = runtime::mailbox::Mailbox::workspace_local(
        &runtime::mailbox::local_pair_root_in(&workspace.config_home),
        PEER.into(),
    );
    peer.ensure_presence().unwrap();
    peer.send(summary_message(PEER, agent, BODY, SUMMARY))
        .unwrap();
    timeout(RECV_TIMEOUT, async {
        let mut saw_summary = false;
        let mut answer = String::new();
        loop {
            let message = client.recv().await;
            if message["params"]["sessionId"] != session_id {
                continue;
            }
            let update = &message["params"]["update"];
            if update["sessionUpdate"] == "user_message_chunk" {
                assert_eq!(
                    message["params"]["_meta"]["sudocode"]["a2a"]["summary"],
                    SUMMARY
                );
                assert!(update["content"]["text"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("summary=\"{SUMMARY}\"")));
                saw_summary = true;
            }
            if update["sessionUpdate"] == "agent_message_chunk" {
                answer.push_str(update["content"]["text"].as_str().unwrap_or_default());
            }
            if saw_summary && answer.contains("ACP-SUMMARY-COMPLETE") {
                break;
            }
        }
    })
    .await
    .expect("live peer summary turn completes");
    let conversations = peer.list_conversations().unwrap();
    assert_eq!(conversations.len(), 1);
    let (replies, _) = peer.poll_conversation(&conversations[0], 0, 0).unwrap();
    assert!(
        replies
            .iter()
            .any(|reply| reply.body == SUMMARY && reply.from == agent && reply.to == PEER),
        "the model must read the summary and actually send it: {replies:?}"
    );
    let saved = runtime::SessionStore::from_cwd(&workspace.root)
        .unwrap()
        .load_session("latest")
        .unwrap()
        .session;
    assert!(saved
        .messages()
        .iter()
        .flat_map(|message| &message.blocks)
        .any(|block| matches!(block, runtime::ContentBlock::Text { text }
            if text.contains(&format!("summary=\"{SUMMARY}\"")))));
    client.shutdown().await;
    workspace.cleanup();
}

#[tokio::test]
async fn live_subagent_smoke_stdio() {
    let Some(token) = proxy_token() else {
        return;
    };

    let workspace = TestWorkspace::new("live-subagent-stdio");
    workspace.create();
    workspace.write_sudocode_json();

    let mut client = spawn_stdio_client_with_mode(&workspace, &token, "danger-full-access");
    run_subagent_scenarios(&mut client, &workspace).await;
    client.shutdown().await;
    workspace.cleanup();
}

#[tokio::test]
async fn live_anthropic_smoke_ws() {
    let Some(token) = proxy_token() else {
        return;
    };

    let workspace = TestWorkspace::new("live-ws");
    workspace.create();
    workspace.write_sudocode_json();

    let mut client = spawn_ws_client(&workspace, &token).await;
    run_live_scenarios(&mut client, &workspace).await;
    client.shutdown().await;
    workspace.cleanup();
}

/// Run the live harness under an explicit parent budget without mutating this
/// test process's environment. The peer sends heartbeats until the production
/// stream reader recovers, then answers the identical request.
#[tokio::test]
async fn inherited_idle_budget_recovers_a_heartbeat_only_stream() {
    const TEST: &str = "inherited_idle_budget_recovers_a_heartbeat_only_stream";
    const FIXTURE_CHILD: &str = "SCODE_ACP_IDLE_BUDGET_FIXTURE";
    if std::env::var_os(FIXTURE_CHILD).is_some() {
        let workspace = TestWorkspace::new("idle-budget");
        workspace.create();
        workspace.write_sudocode_json();
        let mut client = spawn_stdio_client(&workspace, "test-idle-budget");
        run_live_scenarios(&mut client, &workspace).await;
        client.shutdown().await;
        workspace.cleanup();
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let peer = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            connections.spawn(answer_idle_budget_request(socket, captured.clone()));
        }
    });
    let output = timeout(
        Duration::from_secs(30),
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(FIXTURE_CHILD, "1")
            .env("PROXY_AUTH_TOKEN", "test-idle-budget")
            .env("PROXY_BASE_URL", endpoint)
            .env("SCODE_LIVE_MODEL", "grok")
            .env("SUDOCODE_API_READ_TIMEOUT", "2")
            .env_remove("SCODE_LOG_PATH")
            .kill_on_drop(true)
            .output(),
    )
    .await;
    peer.abort();
    let output = output
        .expect("the live harness must preserve the parent's idle budget")
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "one empty-stream recovery, no harness retry"
    );
    assert_eq!(
        requests[0], requests[1],
        "recovery must preserve the request"
    );
}

async fn answer_idle_budget_request(
    socket: tokio::net::TcpStream,
    captured: Arc<Mutex<Vec<Value>>>,
) {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let is_query = line.starts_with("POST /v1/chat/completions ");
    let is_catalog = line.starts_with("GET /v1/models ");
    let mut length = 0;
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();
    let mut socket = socket.into_inner();
    if is_catalog {
        let body = r#"{"data":[{"id":"grok-3"}]}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        return;
    }
    assert!(is_query, "unexpected fixture route");
    let index = {
        let mut requests = captured.lock().unwrap();
        requests.push(serde_json::from_slice::<Value>(&body).unwrap());
        requests.len()
    };
    if index == 1 {
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n").await.unwrap();
        while socket.write_all(b": ping\n\n").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    } else {
        let body = concat!(
            "data: {\"id\":\"idle-budget\",\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\n",
            "data: {\"id\":\"idle-budget\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"idle-budget\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":1}}\n\n",
            "data: [DONE]\n\n",
        );
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Recursively find the first `.jsonl` file under `dir`.
fn find_jsonl_file(dir: &std::path::Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_jsonl_file(&path) {
                return Some(found);
            }
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            return Some(path);
        }
    }
    None
}

fn subagent_calculation_prompt() -> String {
    let model = std::env::var("SCODE_LIVE_MODEL").unwrap_or_else(|_| "sonnet".to_string());
    let tasks: Vec<_> = ["101 + 102", "201 + 202", "301 + 302"]
        .into_iter()
        .enumerate()
        .map(|(index, expression)| {
            json!({
                "model": model,
                "description": format!("calc {}", index + 1),
                "prompt": format!("What is {expression}? Reply with ONLY the number."),
            })
        })
        .collect();
    format!(
        "Use the Agent tool exactly three times, once for each complete argument object below.\n\
         Do not answer the calculations yourself or reuse a different task's prompt.\n\
         Omit auth_mode: every child must inherit this session's current credential path.\n\
         No switch to subscription or api-key authentication is requested.\n\n{}\n\n\
         After all three agents return, output only JSON with a results array in task order.",
        serde_json::to_string_pretty(&tasks).unwrap()
    )
}

fn report_subagent_notifications(
    notifs: &[Value],
    agent_starts: &[&Value],
    completed_updates: &[&Value],
    failed_updates: &[&Value],
    spawn_manifests: &[String],
) {
    // Log all notifications for diagnostics on CI failures.
    eprintln!(
        "subagent test: {} notifications, {} Agent starts, {} completed updates, {} failed updates, results: {:?}",
        notifs.len(),
        agent_starts.len(),
        completed_updates.len(),
        failed_updates.len(),
        spawn_manifests,
    );
    for (i, n) in notifs.iter().enumerate() {
        let update = &n["params"]["update"];
        let session_update = update["sessionUpdate"].as_str().unwrap_or("unknown");
        eprintln!(
            "  notif[{i}]: sessionUpdate={session_update} title={} status={}",
            update["title"], update["status"]
        );
    }
    for start in agent_starts {
        let update = &start["params"]["update"];
        eprintln!(
            "  delegated[{}]: {}",
            update["toolCallId"], update["rawInput"]
        );
    }
    for (i, u) in completed_updates.iter().enumerate() {
        eprintln!("  completed[{i}]: {}", serde_json::to_string(u).unwrap());
    }
    for (i, u) in failed_updates.iter().enumerate() {
        eprintln!(
            "  failed[{i}]: rawOutput={}",
            u["params"]["update"]["rawOutput"]
        );
    }
}

fn assert_subagent_turn_response(resp: &Value) {
    let result = &resp["result"];
    assert_eq!(
        result["stopReason"],
        "end_turn",
        "subagent prompt stopReason should be end_turn; full response: {}",
        serde_json::to_string(resp).unwrap_or_default()
    );
    assert!(
        result.get("usage").is_some(),
        "subagent prompt response should include usage; full response: {}",
        serde_json::to_string(resp).unwrap_or_default()
    );
}
