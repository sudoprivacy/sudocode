//! Discovered send addresses and durable peer delivery through a real PTY.
mod common;

use std::time::Duration;

use common::TestEnv;
use mock_anthropic_service::UNIFIED_SEND_RECIPIENT;
use runtime::mailbox::{local_pair_root_in, Mailbox};
use serde_json::{json, Value};

const BODY: &str = "hello from the discovered agent address";
const EARLIER: &str = "Earlier queued send previous to old-peer: delivery unknown";

#[test]
fn peer_refresh_distinguishes_exit_from_an_incomplete_or_unknown_report() {
    let env = TestEnv::new_mock("agent-directory-presence");
    let start = |name| {
        common::node_home::pin_agent_name(env.workspace_root(), name);
        let mut cli = spawn_interactive(&env, &["--permission-mode", "read-only"]);
        cli.resize(32, 110).unwrap();
        common::expect_input_line_cleared(&cli, env.timeout(), "directory ready");
        cli
    };
    let peer = "directory-writer";
    let mut reader = start("directory-reader");
    open_empty_peer_tab(&mut reader, env.timeout());
    let mut writer = start(peer);
    reader.send("r").unwrap();
    common::expect_screen(
        &reader,
        |s| s.contains("directory-writer · online"),
        env.timeout(),
        "second process is attending",
    );
    writer.send("/exit\r").unwrap();
    assert_eq!(writer.expect_eof().unwrap(), 0);
    let pair_root = local_pair_root_in(env.config_home());
    let other = Mailbox::workspace_local(&pair_root, "other-peer".into());
    other.ensure_presence().unwrap();

    // A third route owns its entry but cannot establish this peer's state.
    // Drive the same socket protocol as the second process above.
    let routes = pair_root.join("runtime-instances");
    let route = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    route.set_nonblocking(true).unwrap();
    let owner = std::fs::File::create_new(routes.join("partial.owner.lock")).unwrap();
    owner.try_lock().unwrap();
    let entry = json!({
        "version": 2, "directory_id": "partial",
        "endpoint": route.local_addr().unwrap(), "token": "fixture"
    });
    std::fs::write(routes.join("partial.json"), entry.to_string()).unwrap();
    for (report, expected) in [
        (Value::Null, "Directory unavailable"),
        (
            json!({"version":2,"zone_id":"root","complete":false,"agents":[]}),
            "incomplete zone directory",
        ),
        (
            json!({"version":1,"zone_id":"root","complete":true,"agents":[]}),
            "invalid runtime presence response",
        ),
    ] {
        reader.send("r").unwrap();
        answer_directory_probe(&route, &entry, &report, env.timeout());
        common::expect_screen(
            &reader,
            |s| {
                s.contains(expected)
                    && s.contains("Peer activity unknown")
                    && !s.contains("No peers in this snapshot")
                    && !s.contains(peer)
                    && !s.contains("other-peer")
            },
            env.timeout(),
            expected,
        );
    }
    let mixed = json!({"version":2,"zone_id":"root","complete":true,"agents":[
        {"name":peer,"state":"unknown"},{"name":"other-peer","state":"online"}
    ]});
    reader.send("r").unwrap();
    answer_directory_probe(&route, &entry, &mixed, env.timeout());
    common::expect_screen(
        &reader,
        |s| {
            s.contains("directory-writer · unknown peer activity")
                && s.contains("other-peer · online")
                && !s.contains("directory-writer · online")
                && !s.contains("Peer activity unknown")
                && !s.contains("unavailable")
        },
        env.timeout(),
        "expired attendance affects only that peer",
    );
    // The retired route's leftover entry is no longer part of the snapshot.
    drop(owner);
    reader.send("r").unwrap();
    common::expect_screen(
        &reader,
        |s| {
            s.contains(peer)
                && s.contains("other-peer")
                && !s.contains(" · online")
                && !s.contains("unknown peer activity")
                && !s.contains("unavailable")
        },
        env.timeout(),
        "the address remains after exit without an online indicator",
    );
    assert_eq!(env.captured_message_bodies(), Vec::<String>::new());
    reader.send("\x1b").unwrap();
    common::expect_input_line_cleared(&reader, env.timeout(), "back to editor");
    reader.send("/exit\r").unwrap();
    assert_eq!(reader.expect_eof().unwrap(), 0);
}

fn open_empty_peer_tab(reader: &mut pty_expect::PtySession, timeout: Duration) {
    reader.send("\x1b[D").unwrap();
    common::expect_screen(
        reader,
        |s| s.contains("No subagents in this session"),
        timeout,
        "subagents tab",
    );
    reader.send("\x1b[C").unwrap();
    common::expect_screen(
        reader,
        |s| {
            s.contains("No peers in this snapshot")
                && !s.contains("Peer activity unknown")
                && !s.contains("unavailable")
        },
        timeout,
        "a successful empty snapshot",
    );
}

fn answer_directory_probe(
    listener: &std::net::TcpListener,
    entry: &Value,
    report: &Value,
    timeout: Duration,
) {
    use std::io::{Read, Write};

    let start = std::time::Instant::now();
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("expected a directory probe: {e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(timeout)).unwrap();
    socket.set_write_timeout(Some(timeout)).unwrap();
    let mut size = [0; 4];
    socket.read_exact(&mut size).unwrap();
    let len = u32::from_be_bytes(size) as usize;
    assert!(len <= 4096);
    let mut body = vec![0; len];
    socket.read_exact(&mut body).unwrap();
    assert_eq!(&serde_json::from_slice::<Value>(&body).unwrap(), entry);
    if report.is_null() {
        // The route is still owned, but the connection closes before its reply.
        return;
    }
    let bytes = serde_json::to_vec(report).unwrap();
    let size = u32::try_from(bytes.len()).unwrap();
    socket.write_all(&size.to_be_bytes()).unwrap();
    socket.write_all(&bytes).unwrap();
}

#[test]
fn peer_navigation_uses_empty_input_and_refreshes_without_starting_a_turn() {
    let env = TestEnv::new("agent-directory-navigation");
    let pair_root = local_pair_root_in(env.config_home());
    let first = Mailbox::workspace_local(&pair_root, "attention-peer-one".into());
    first.ensure_presence().unwrap();
    let mut cli = spawn_interactive(&env, &["--permission-mode", "read-only"]);
    cli.resize(32, 110).unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "navigation ready");
    let before = common::turn_status_marker(&cli);
    cli.send("keep-this-text").unwrap();
    common::expect_input_line(&cli, "keep-this-text", env.timeout(), "typed buffer");
    cli.send("\x1b[D!").unwrap();
    common::expect_input_line(
        &cli,
        "keep-this-tex!t",
        env.timeout(),
        "left still edits text",
    );
    cli.send("\x15").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "empty input");
    cli.send("\x1b[D").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("No subagents in this session"),
        env.timeout(),
        "subagents tab",
    );
    cli.send("\x1b[C").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Peers · snapshot") && s.contains("attention-peer-one"),
        env.timeout(),
        "peer snapshot",
    );

    let second = Mailbox::workspace_local(&pair_root, "attention-peer-two".into());
    second.ensure_presence().unwrap();
    cli.send("r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("attention-peer-two"),
        env.timeout(),
        "explicit refresh",
    );
    cli.send("\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Peers · details") && s.contains("Esc back"),
        env.timeout(),
        "peer details",
    );
    cli.resize(16, 46).unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Peers · details"),
        env.timeout(),
        "small peer panel",
    );
    cli.send("\x1b").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Peers · snapshot"),
        env.timeout(),
        "back to peers",
    );
    cli.send("\x1b").unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "back to editor");
    assert_eq!(
        common::turn_status_marker(&cli),
        before,
        "navigation must not create a model turn"
    );
    if env.is_mock() {
        assert!(
            env.captured_message_bodies().is_empty(),
            "navigation must not call the provider"
        );
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

// Only the earlier outcome is staged. Discovery, sending, collection and
// session replay all go through the real CLI on the temporary profile.
fn stage_previous_outcome(env: &TestEnv) {
    use runtime::mailbox::InboxConvention;
    use runtime::send_outbox::{SendOutbox, SendOutcome};
    let actor = "directory-sender";
    let path = env.config_home().join("settings.json");
    let mut settings: Value = if path.exists() {
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    } else {
        json!({})
    };
    settings["agentName"] = json!(actor);
    std::fs::write(path, settings.to_string()).unwrap();
    let root = local_pair_root_in(env.config_home());
    let namespace = InboxConvention::new(root.to_string_lossy().into_owned()).agents_dir();
    let queue = SendOutbox::in_config_home(env.config_home(), &namespace, actor);
    let envelope = serde_json::from_value(json!({
        "from":actor, "to":"old-peer", "send_id":"previous", "body":"old body"
    }))
    .unwrap();
    queue.queue(&envelope).unwrap();
    let entry = queue.list().unwrap().pop().unwrap();
    queue.settle(&entry, SendOutcome::Unknown).unwrap();
}

#[test]
fn discovered_agent_list_address_delivers_to_the_peer() {
    let env = TestEnv::new("agent-directory-address");
    if env.is_mock() {
        stage_previous_outcome(&env);
    }
    let peer = Mailbox::workspace_local(
        &local_pair_root_in(env.config_home()),
        UNIFIED_SEND_RECIPIENT.into(),
    );
    peer.ensure_presence().unwrap();
    let mut cli = spawn_interactive(&env, &["--permission-mode", "danger-full-access"]);
    cli.resize(50, 120).unwrap();
    common::expect_input_line_cleared(&cli, env.timeout(), "directory ready");
    if env.is_mock() {
        // The existing batch fixture drives real tools. Copy the address from
        // the CLI's actual result before requesting delivery in the next turn.
        complete_turn(
            &mut cli,
            &format!(
                "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}",
                json!([{"id": "directory-list", "name": "agent_list", "input": {}}]),
            ),
        );
        let result = captured_tool_result(&env, "directory-list");
        let listing: Value = serde_json::from_str(&result).unwrap();
        assert!(listing.get("earlier_queued_sends").is_none());
        let peer_row = listing["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == UNIFIED_SEND_RECIPIENT)
            .expect("discovery must return the fixture peer");
        assert!(peer_row["active"].is_boolean());
        assert!(peer_row
            .as_object()
            .unwrap()
            .keys()
            .all(|key| matches!(key.as_str(), "name" | "active" | "description")));
        let address = peer_row["name"].as_str().unwrap();
        assert_eq!(address, UNIFIED_SEND_RECIPIENT);
        complete_turn(
            &mut cli,
            &format!(
                "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}",
                json!([{"id": "directory-send", "name": "send", "input": {
                    "to": address, "message": BODY, "summary": "directory address roundtrip",
                }}]),
            ),
        );
        captured_tool_result(&env, "directory-send");
    } else {
        // A real model performs discovery and copies the result without a
        // fixture supplying either the address or the tool calls.
        complete_turn(
            &mut cli,
            &format!("Discover the reachable Agents using agent_list. Copy the name returned for {UNIFIED_SEND_RECIPIENT} and use send to send it exactly this message: {BODY}. Use summary: directory address roundtrip. Do not use a shell or create files."),
        );
    }
    assert_cards(&cli, &env);
    let conversations = peer.list_conversations().unwrap();
    if conversations.is_empty() && env.is_mock() {
        for body in env.captured_message_bodies() {
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            eprintln!("Model messages: {}", body["messages"]);
        }
    }
    assert_eq!(
        conversations.len(),
        1,
        "send must address one discovered peer"
    );
    let (messages, _) = peer.poll_conversation(&conversations[0], 0, 0).unwrap();
    assert!(messages.iter().any(|message| message.body == BODY));
    assert!(messages
        .iter()
        .all(|message| message.to == UNIFIED_SEND_RECIPIENT));
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let path = assert_saved_send(&env);
    let mut resumed = spawn_interactive(
        &env,
        &[
            "--resume",
            path.to_str().unwrap(),
            "--permission-mode",
            "read-only",
        ],
    );
    resumed.resize(70, 120).unwrap();
    common::expect_input_line_cleared(&resumed, env.timeout(), "restored directory ready");
    assert_cards(&resumed, &env);
    resumed.send("/exit").unwrap();
    common::expect_input_line(&resumed, "/exit", env.timeout(), "resumed exit typed");
    resumed.send("\r").unwrap();
    assert_eq!(resumed.expect_eof().unwrap(), 0);
}

fn spawn_interactive(env: &TestEnv, args: &[&str]) -> pty_expect::PtySession {
    // Exercise the shipped async input path without the legacy image-paste
    // binding reading the developer's clipboard. Replay tests cover both modes.
    env.spawn_with_env(args, &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")])
}

fn assert_saved_send(env: &TestEnv) -> std::path::PathBuf {
    let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .expect("the actual conversation was saved");
    let saved = runtime::Session::load_from_path(&path).unwrap();
    let raw_result = saved
        .messages()
        .iter()
        .flat_map(|message| &message.blocks)
        .find_map(|block| match block {
            runtime::ContentBlock::ToolResult {
                tool_name,
                output,
                is_error: false,
                ..
            } if tool_name == "send" => Some(output.as_str()),
            _ => None,
        })
        .expect("the live model must choose send, with a successful real result");
    let result: Value = serde_json::from_str(raw_result).unwrap();
    assert_eq!(
        result["routing"]["content"], BODY,
        "presentation never clips model context"
    );
    assert!(
        result["routing"]["mailbox_path"].is_string(),
        "retain the full source result"
    );
    if env.is_mock() {
        let reports = result["earlier_queued_sends"].as_array().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].as_str().unwrap().starts_with(EARLIER));
        assert_eq!(
            raw_result,
            captured_tool_result(env, "directory-send"),
            "the provider and saved transcript retain the same result bytes"
        );
    }
    path
}

fn assert_cards(cli: &pty_expect::PtySession, env: &TestEnv) {
    let screen = common::expect_screen_settled(
        cli,
        |screen| screen.contains("AgentList") && screen.contains("Sent to inbox"),
        env.timeout(),
        "discovery and delivery cards",
    );
    for expected in [
        "agent  ",
        UNIFIED_SEND_RECIPIENT,
        &format!("Send → {UNIFIED_SEND_RECIPIENT} · Sent to inbox"),
        "Summary: directory address roundtrip",
        BODY,
    ] {
        assert!(screen.contains(expected), "missing {expected}: {screen}");
    }
    assert!(
        !screen.contains("routing:"),
        "nested receipt JSON should not be rendered: {screen}"
    );
    assert!(
        !screen.contains("mailbox_path:"),
        "physical paths should stay in the source result"
    );
    let send_card = screen
        .split_once("╭─ Send →")
        .and_then(|(_, card)| card.split_once("╰─"))
        .expect("the completed send card is framed")
        .0;
    if env.is_mock() {
        assert_eq!(screen.matches(EARLIER).count(), 1, "{screen}");
        assert!(send_card.contains(EARLIER), "{send_card}");
        assert!(!screen.contains("old body"));
    }
    assert!(
        !send_card.contains("To: "),
        "recipient must not be repeated in the card: {send_card}"
    );
}

fn complete_turn(cli: &mut pty_expect::PtySession, prompt: &str) {
    let before = common::turn_status_marker(cli);
    // This journey enters text; bracketed paste can read the desktop image clipboard.
    cli.send(prompt).unwrap();
    common::expect_input_line(
        cli,
        &prompt[..prompt.len().min(60)],
        common::DEFAULT_TIMEOUT,
        "directory input",
    );
    cli.send("\r").unwrap();
    common::expect_turn_complete_after(cli, &before, Duration::from_secs(90), "discovery and send");
}

fn captured_tool_result(env: &TestEnv, call_id: &str) -> String {
    let bodies = env.captured_message_bodies();
    let request: Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == call_id)
        .expect("the model must receive the real tool result");
    assert_ne!(result["is_error"], true, "tool failed: {result}");
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect()
}
