//! Existing terminal -> single scode process -> authenticated managed admission.
//! Run through e2e/nexus-a2a/run-managed-subprocess.sh; never use the developer's node.
mod common;
use common::node_home;
use common::session_controller;

use std::path::Path;
use std::time::{Duration, Instant};

use a2a::session::{SessionCodec, SessionEndpoint, SessionPayload, SessionSide};
use nexus_vfs_client::NexusVfsClient;
use serde_json::{json, Value};

fn call(client: &NexusVfsClient, method: &str, params: &Value) -> Result<Value, String> {
    let bytes = client
        .call(method, &serde_json::to_vec(params).unwrap(), "")
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_cli_inherits_terminal_reads_a_real_file_and_retires_its_instance() {
    managed_cli_journey(Journey::Fresh);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_cli_reuses_a_retained_conversation_with_a_new_control_attachment() {
    managed_cli_journey(Journey::Retained);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_cli_remains_interactive_when_its_external_reader_falls_behind() {
    managed_cli_journey(Journey::StalledReader);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_cli_delivers_coalesced_text_before_the_provider_finishes() {
    managed_cli_journey(Journey::Streaming);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Journey {
    Fresh,
    Retained,
    StalledReader,
    Streaming,
}

fn managed_cli_journey(journey: Journey) {
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap();
    let bundle = std::env::var("NEXUS_A2A_TEST_CERT_DIR").unwrap();
    let credential = runtime::nexus_mailbox::AgentCredential::load(&bundle).unwrap();
    let controller_name = credential.agent.clone();
    let client = runtime::nexus_mailbox::Config {
        endpoint: endpoint.clone(),
        agent: credential.agent,
        tls: credential.tls,
    }
    .connect()
    .unwrap();
    let env = common::TestEnv::new_mock("managed-native-real-daemon");
    let agent = format!("native-terminal-{}-{journey:?}", std::process::id());
    node_home::pin_agent_name(env.workspace_root(), &agent);
    let node = node_home::NodeHome::new(
        "managed-native",
        &endpoint,
        &controller_name,
        Path::new(&bundle),
    );
    let home = node.env();
    let live = matches!(journey, Journey::Fresh | Journey::Retained)
        && std::env::var("NEXUS_A2A_MODEL_LIVE").as_deref() == Ok("1");
    let model = configure_model(&env, live);
    let nonce = format!("NATIVE_FILE_CONTENT_{}", std::process::id());
    std::fs::write(env.workspace_root().join("fixture.txt"), &nonce).unwrap();
    if journey == Journey::Retained {
        seed_retired_conversation(&client, &agent, env.workspace_root());
    }
    let mut terminal = env.spawn_binary_with_env(
        &common::scode_bin(),
        &[
            "managed",
            "--controller-agent-name",
            &controller_name,
            "--",
            "--auth",
            "api-key",
            "--model",
            &model,
            "--permission-mode",
            "read-only",
        ],
        &[
            (home[0].0, home[0].1.as_str()),
            (home[1].0, home[1].1.as_str()),
        ],
    );
    terminal.set_default_timeout(Duration::from_secs(90));
    common::expect_screen(
        &terminal,
        |screen| screen.contains('❯'),
        Duration::from_secs(30),
        "managed native prompt",
    );
    let started = session_controller::wait_native_session(&client, &agent);
    #[cfg(unix)]
    assert_single_native_process(terminal.process_id().expect("terminal process"));
    assert_eq!(started["agent_id"], agent);
    assert!(
        started["os_pid"].is_null(),
        "the daemon does not own this OS process"
    );
    assert!(started["durable_session_id"].as_str().is_some());
    if journey == Journey::StalledReader {
        assert_stalled_reader(&env, &mut terminal, &client, &started);
        return;
    }
    let controller = session_controller::Controller::attach_native(&client, &started, "");
    assert_eq!(
        controller.session_id(),
        started["durable_session_id"].as_str().unwrap()
    );
    if journey == Journey::Streaming {
        assert_stream_delivery(&env, &mut terminal, &controller);
    } else {
        assert_dual_file_reads(&env, &mut terminal, &controller, &started, &nonce, live);
    }
    let closed = controller.request(
        "session/close",
        json!({"sessionId":controller.session_id()}),
    );
    assert!(closed.get("result").is_some(), "{closed}");
    assert_eq!(terminal.expect_eof().unwrap(), 0);
    controller.wait_closed();
    await_retirement(&client, &started);
}

fn raw_request(
    transport: &mut session_controller::ControllerTransport,
    id: &str,
    method: &str,
    params: Value,
) -> Value {
    let mut message = json!({"jsonrpc":"2.0","id":id,"method":method});
    message["params"] = params;
    transport.send(message).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "no ACP reply for {method}");
        if let Some(SessionPayload::Rpc { message }) = transport.receive().unwrap() {
            if message["id"] == id {
                assert!(message.get("result").is_some(), "{message}");
                return message["result"].clone();
            }
        }
    }
}

fn assert_stream_delivery(
    env: &common::TestEnv,
    terminal: &mut pty_expect::PtySession,
    controller: &session_controller::Controller,
) {
    let document = "先看这里👩🏽‍💻，再试 e\u{301}。StreamingComplete";
    let prompt =
        common::terminal_host::prose_prompt(env, document, json!({"chunk_chars":1,"delay_ms":1}));
    let marker = common::turn_status_marker(terminal);
    terminal.send(&format!("{prompt}\r")).unwrap();
    // The model cannot close its block until the controller has the tail.
    // A buffer flushed only by the next engine event would deadlock here.
    let mut received = String::new();
    let mut chunks = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    while received.len() < document.len() {
        let message = controller
            .next_notification(deadline.saturating_duration_since(Instant::now()))
            .expect("missing ACP text before provider release");
        let update = &message["params"]["update"];
        if update["sessionUpdate"] != "agent_message_chunk" {
            continue;
        }
        let text = update["content"]["text"].as_str().unwrap();
        if chunks == 0 {
            assert_eq!(text, "先", "do not hold the first delta");
        }
        received.push_str(text);
        assert!(document.starts_with(&received), "out of order: {received}");
        chunks += 1;
    }
    assert!(chunks < document.chars().count(), "no text was coalesced");
    assert_eq!(received, document);
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    common::expect_turn_complete_after(terminal, &marker, env.timeout(), "stream completed");
    common::expect_screen(
        terminal,
        |s| s.contains("StreamingComplete"),
        env.timeout(),
        "native stream",
    );
    let status = controller.request(
        "_sudocode/session/status",
        json!({"sessionId":controller.session_id()}),
    );
    assert_eq!(status["result"]["foreground"]["state"], "idle");
    assert!(
        !controller
            .drain_notifications()
            .iter()
            .any(|message| message["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "duplicate text after provider release"
    );
    assert_eq!(env.captured_message_count(), 1);
}

// Keep at least the original number of published updates even when every
// eligible group of four one-character deltas fits in one ACP notification.
const STALLED_UPDATES: usize = 3100;

fn stream_without_controller_reads(
    env: &common::TestEnv,
    terminal: &mut pty_expect::PtySession,
) -> String {
    let ready = env.workspace_root().join("stalled-stream-ready");
    let release = env.workspace_root().join("stalled-stream-release");
    // Bound each Markdown paragraph so the end marker is visible before
    // message_stop even when the terminal freezes an oversized live preview.
    let paragraph = format!("{}\n\n", "x".repeat(STALLED_UPDATES));
    let document = format!("{}SlowReaderComplete", paragraph.repeat(4));
    let prompt = common::terminal_host::prose_prompt(
        env,
        &document,
        json!({"chunk_chars":1,"delay_ms":0,"start_ready":ready,"start_release":release}),
    );
    let marker = common::turn_status_marker(terminal);
    terminal.send(&format!("{prompt}\r")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.is_file() {
        assert!(Instant::now() < deadline, "model stream did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    terminal.send("draft-with-stalled-controller").unwrap();
    common::expect_input_line(
        terminal,
        "draft-with-stalled-controller",
        common::DEFAULT_TIMEOUT,
        "native input with stalled ACP reader",
    );
    std::fs::write(release, "release").unwrap();
    terminal.resize(30, 75).unwrap();
    common::expect_screen(
        terminal,
        |screen| screen.contains("SlowReaderComplete"),
        Duration::from_secs(90),
        "native stream completes without controller reads",
    );
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    common::expect_turn_complete_with_input(
        terminal,
        &marker,
        "draft-with-stalled-controller",
        Duration::from_secs(90),
        "native turn completes with stalled controller",
    );
    common::expect_input_line(
        terminal,
        "draft-with-stalled-controller",
        common::DEFAULT_TIMEOUT,
        "draft survives native output and resize",
    );
    assert_eq!(env.captured_message_count(), 1);
    document
}

fn live_delivery_state(
    client: &NexusVfsClient,
    started: &Value,
) -> a2a::session_live::ReadSessionResponse {
    serde_json::from_value(
        call(
            client,
            "managed_agent.session_read_v1",
            &json!({
                "session_id": started["session_id"],
                "channel_id": started["session_endpoint"]["channel_id"],
                "after_sequence": 0, "timeout_ms": 0
            }),
        )
        .unwrap(),
    )
    .unwrap()
}

fn await_published_model_updates(
    client: &NexusVfsClient,
    started: &Value,
    initial: u64,
    minimum_updates: u64,
) {
    // Inspect delivery without advancing the stalled controller's cursor.
    // Keep the same progress deadlines; live delivery is not a
    // durable append acknowledgement and never enters the peer conversation.
    let target = initial + minimum_updates;
    let mut previous = initial;
    while previous < target {
        let checkpoint = (previous + 128).min(target);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let tail = live_delivery_state(client, started).latest_sequence;
            if tail >= checkpoint {
                previous = tail;
                break;
            }
            assert!(
                Instant::now() < deadline,
                "ACP output stalled: published {tail}, next checkpoint {checkpoint}, final target {target}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn assert_stalled_reader(
    env: &common::TestEnv,
    terminal: &mut pty_expect::PtySession,
    client: &std::sync::Arc<NexusVfsClient>,
    started: &Value,
) {
    // No worker drains this real controller in the background. After the
    // handshake, leave its cursor untouched while the native terminal runs.
    let mut transport = session_controller::ControllerTransport::new(client, started, "");
    raw_request(
        &mut transport,
        "slow-init",
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{}}),
    );
    let listed = raw_request(&mut transport, "slow-list", "session/list", json!({}));
    assert_eq!(
        listed["sessions"][0]["sessionId"],
        started["durable_session_id"]
    );
    let endpoint: SessionEndpoint =
        serde_json::from_value(started["session_endpoint"].clone()).unwrap();
    assert_eq!(endpoint.protocol, a2a::session::LIVE_SESSION_PROTOCOL);
    assert_eq!(endpoint.transcript, "");
    let initial_tail = live_delivery_state(client, started).latest_sequence;
    let document = stream_without_controller_reads(env, terminal);
    let completed_tail = live_delivery_state(client, started).latest_sequence;
    eprintln!(
        "SLOW_READER: initial tail={initial_tail}, terminal-complete tail={completed_tail}, model chunks={}",
        document.chars().count()
    );
    await_published_model_updates(
        client,
        started,
        initial_tail,
        u64::try_from(STALLED_UPDATES).unwrap(),
    );
    let ready =
        session_controller::wait_native_session(client, started["agent_id"].as_str().unwrap());
    assert_eq!(
        ready["session_id"], started["session_id"],
        "the original host must remain alive and publish its current idle state"
    );
    // The real model burst must cross the live transport's actual
    // bound. Do not inject traffic, change its limit or advance the reader.
    let retained = live_delivery_state(client, started);
    assert!(retained.resync_required && retained.frames.is_empty());
    assert!(retained.earliest_sequence > initial_tail + 1);
    let stale = transport.receive().unwrap_err();
    assert!(
        stale.contains("explicit session recovery is required"),
        "{stale}"
    );
    assert!(transport.restart_live_delivery().unwrap().resync_required);
    let recovered = raw_request(
        &mut transport,
        "slow-recover",
        "_sudocode/session/recover",
        json!({"sessionId":started["durable_session_id"]}),
    );
    assert_eq!(recovered["display"], "separate_snapshot");
    assert_eq!(recovered["livePrefixAvailable"], false);
    assert_eq!(recovered["inputReplay"], "never");
    assert_eq!(
        recovered["current"]["status"]["foreground"]["state"],
        "idle"
    );
    assert_recovered_text(&recovered["history"]["text"], &document);
    assert_eq!(
        env.captured_message_count(),
        1,
        "recovery never resubmits a prompt"
    );
    common::expect_input_line(
        terminal,
        "draft-with-stalled-controller",
        common::DEFAULT_TIMEOUT,
        "recovery leaves the terminal draft intact",
    );
    assert_history_pages(env, terminal, &mut transport, started);
    raw_request(
        &mut transport,
        "slow-close",
        "session/close",
        json!({"sessionId":started["durable_session_id"]}),
    );
    assert_eq!(terminal.expect_eof().unwrap(), 0);
    await_retirement(client, started);
}

fn assert_recovered_text(jsonl: &Value, expected: &str) {
    let messages: Vec<Value> = jsonl
        .as_str()
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        messages.iter().any(|message| message["role"] == "assistant"
            && message["blocks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["text"] == expected)),
        "snapshot must contain the full persisted assistant message"
    );
}

fn assert_history_pages(
    env: &common::TestEnv,
    terminal: &mut pty_expect::PtySession,
    transport: &mut session_controller::ControllerTransport,
    started: &Value,
) {
    let document = format!("{}PagedHistoryComplete", "中文 🎉 history\n".repeat(11000));
    // The first stream already proved overflow. This second native turn tests
    // UTF-8 history beyond one wire page without repeating the slow-reader load.
    let prompt = common::terminal_host::prose_prompt(
        env,
        &document,
        json!({"chunk_chars":4096,"delay_ms":0}),
    );
    let marker = common::turn_status_marker(terminal);
    terminal.send(&format!("\u{15}{prompt}\r")).unwrap();
    common::expect_turn_complete_after(
        terminal,
        &marker,
        Duration::from_secs(90),
        "long native history completed",
    );
    let mut page = raw_request(
        transport,
        "history-first",
        "_sudocode/session/recover",
        json!({"sessionId":started["durable_session_id"]}),
    );
    let revision = page["history"]["revision"].clone();
    assert!(page["history"]["nextOffset"].as_u64().is_some());
    let mut text = String::new();
    loop {
        let history = &page["history"];
        assert_eq!(history["revision"], revision);
        assert_eq!(
            history["offset"].as_u64().unwrap(),
            u64::try_from(text.len()).unwrap()
        );
        text.push_str(history["text"].as_str().unwrap());
        let Some(offset) = history["nextOffset"].as_u64() else {
            assert_eq!(
                history["totalBytes"].as_u64().unwrap(),
                u64::try_from(text.len()).unwrap()
            );
            break;
        };
        page = raw_request(
            transport,
            "history-next",
            "_sudocode/session/recover",
            json!({"sessionId":started["durable_session_id"],"offset":offset,"revision":revision}),
        );
        assert!(
            page["current"].is_null(),
            "later pages do not repeat approval delivery"
        );
    }
    assert_recovered_text(&json!(text), &document);
    assert_eq!(
        env.captured_message_count(),
        2,
        "only the two native prompts ran"
    );
}

#[cfg(unix)]
fn assert_single_native_process(root: u32) {
    // Observe the real OS tree after Ready. The former resident launcher would
    // leave two scode entries here, even though its terminal I/O also worked.
    let output = std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output()
        .unwrap();
    assert!(output.status.success());
    let raw = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = raw
        .lines()
        .map(|line| {
            let line = line.trim();
            let (pid, rest) = line.split_once(char::is_whitespace).unwrap();
            let (parent, command) = rest.trim_start().split_once(char::is_whitespace).unwrap();
            (
                pid.parse::<u32>().unwrap(),
                parent.parse::<u32>().unwrap(),
                command.trim(),
            )
        })
        .collect();
    let mut descendants = std::collections::HashSet::from([root]);
    loop {
        let before = descendants.len();
        for (pid, parent, _) in &rows {
            if descendants.contains(parent) {
                descendants.insert(*pid);
            }
        }
        if descendants.len() == before {
            break;
        }
    }
    let binary = common::scode_bin();
    let native: Vec<_> = rows
        .iter()
        .filter(|(pid, _, command)| {
            descendants.contains(pid) && Path::new(command).file_name() == binary.file_name()
        })
        .map(|(pid, _, _)| *pid)
        .collect();
    assert_eq!(
        native,
        vec![root],
        "one scode must perform both admission and native execution"
    );
}

fn seed_retired_conversation(client: &NexusVfsClient, agent: &str, cwd: &Path) {
    // A retired attachment leaves a real participants' conversation.
    // Fill that history before starting a new attachment, as happens in
    // repeated measurements and repeated use of the same managed actor.
    let prior = call(
        client,
        "managed_agent.start_session_v1",
        &json!({"agent_id":agent,"spawn_spec":{
            "cmd":common::scode_bin(),"args":["--version"],
            "env":{},"cwd":cwd}}),
    )
    .unwrap();
    await_retirement(client, &prior);
    let endpoint: SessionEndpoint =
        serde_json::from_value(prior["session_endpoint"].clone()).unwrap();
    let mut codec = SessionCodec::new(endpoint.clone(), SessionSide::Controller).unwrap();
    // Production sealing retains 1,024 hot frames and rolls 512 at a
    // time. Cross that boundary without changing daemon retention policy.
    for id in 0..2050 {
        client
            .stream_write(
                &endpoint.transcript,
                codec
                    .encode(SessionPayload::Rpc {
                        message: json!({"jsonrpc":"2.0","method":"fixture/retired","params":{"id":id}}),
                    })
                    .unwrap(),
                "",
            )
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let truncated = loop {
        if let Err(error) = client.stream_read_at(&endpoint.transcript, 0, false, 0, "") {
            break error;
        }
        assert!(
            Instant::now() < deadline,
            "the real daemon must have trimmed the retired conversation"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let error: Value = serde_json::from_str(&truncated.to_string()).unwrap();
    assert_eq!(error["code"], -32019, "{error}");
}

fn configure_model(env: &common::TestEnv, live: bool) -> String {
    let model = if live {
        std::env::var("NEXUS_A2A_TEST_MODEL").unwrap()
    } else {
        "sonnet".into()
    };
    if live {
        let config = json!({
            "auth_modes":{"api-key":{"anthropic":{
                "baseUrl":std::env::var("NEXUS_A2A_MODEL_URL").unwrap(),
                "apiKey":std::env::var("NEXUS_A2A_MODEL_KEY").unwrap()}}},
            "models":{model.clone():{"alias":model,"name":"managed native acceptance","input":["text"],
                "providers":{"api-key":{"provider":"anthropic","model":model}}}}
        });
        std::fs::write(
            env.config_home().join("sudocode.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
    }
    model
}

fn assert_dual_file_reads(
    env: &common::TestEnv,
    terminal: &mut pty_expect::PtySession,
    controller: &session_controller::Controller,
    started: &Value,
    nonce: &str,
    live: bool,
) {
    let prompt = if live {
        "Read fixture.txt and report its exact contents.".to_string()
    } else {
        env.prompt(
            "Read fixture.txt and report its exact contents.",
            "read_file_roundtrip",
        )
    };
    let marker = common::turn_status_marker(terminal);
    terminal.send(&format!("{prompt}\r")).unwrap();
    common::expect_screen(
        terminal,
        |screen| screen.contains(nonce),
        Duration::from_secs(90),
        "real file content in native scrollback",
    );
    common::expect_turn_complete_after(
        terminal,
        &marker,
        Duration::from_secs(90),
        "native file turn completed",
    );
    let status = controller.request(
        "_sudocode/session/status",
        json!({"sessionId":controller.session_id()}),
    );
    assert_eq!(status["result"]["foreground"]["state"], "idle");
    assert_eq!(
        status["result"]["durableSessionId"],
        started["durable_session_id"]
    );
    // A fresh value requires a new tool read through the other input surface;
    // replaying the terminal turn cannot satisfy this ACP journey.
    let updated = format!("UPDATED_NATIVE_FILE_CONTENT_{}", std::process::id());
    std::fs::write(env.workspace_root().join("fixture.txt"), &updated).unwrap();
    // The external controller prompts this very same engine and real terminal.
    let marker = common::turn_status_marker(terminal);
    let prompted = controller.model_prompt(json!({"sessionId":controller.session_id(),
        "prompt":[{"type":"text","text":prompt}]}));
    assert!(prompted.get("result").is_some(), "{prompted}");
    common::expect_turn_complete_after(
        terminal,
        &marker,
        Duration::from_secs(90),
        "ACP turn rendered in the same native terminal",
    );
    common::expect_screen(
        terminal,
        |screen| screen.contains(&updated),
        Duration::from_secs(90),
        "ACP reads the updated file in the same real workspace",
    );
}

fn await_retirement(client: &NexusVfsClient, started: &Value) {
    // The service publishes Closed before retiring the registry entry. Observe
    // that real lifecycle completion instead of racing the reader against it.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match call(
            client,
            "managed_agent.get_session_v1",
            &json!({"session_id":started["session_id"]}),
        ) {
            Err(error) => {
                assert!(error.contains("unknown session_id"), "{error}");
                break;
            }
            Ok(session) => assert!(
                Instant::now() < deadline,
                "instance was not retired: {session}"
            ),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
