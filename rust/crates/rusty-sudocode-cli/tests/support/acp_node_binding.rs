//! Consumer acceptance through the existing real ACP stdio harness.
//! This exercises unavailable node bindings, not successful node enrollment.

use super::{
    node_home, pin_agent_name, set_session_mode, spawn_stdio_client, AcpTestClient, TestWorkspace,
    Transport,
};
use mock_anthropic_service::MockAnthropicService;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

async fn expect_tool_error(
    client: &mut AcpTestClient,
    method: &str,
    params: Value,
    expected: &str,
) -> String {
    let (_, response) = client.send_request(method, params).await;
    assert!(
        response.get("error").is_none(),
        "preserve the actual tool result: {response}"
    );
    assert_eq!(response["result"]["isError"], true);
    let content = response["result"]["content"].as_str().unwrap();
    assert!(
        content.contains(expected),
        "expected {expected:?}: {response}"
    );
    content.to_string()
}

fn pending_workspace(endpoint: &str, agent: &str) -> (TestWorkspace, std::path::PathBuf) {
    pending_workspace_on_node(endpoint, agent, "127.0.0.1:1")
}

fn pending_workspace_on_node(
    endpoint: &str,
    agent: &str,
    node_endpoint: &str,
) -> (TestWorkspace, std::path::PathBuf) {
    let workspace = TestWorkspace::new("pending-node-binding");
    workspace.create();
    workspace.write_sudocode_json(endpoint);
    pin_agent_name(&workspace.root, agent);
    let agents = workspace.root.join("node-credentials");
    fs::create_dir_all(&agents).unwrap();
    let run = workspace.home.join(".nexus/run");
    fs::create_dir_all(&run).unwrap();
    fs::write(
        run.join("node.json"),
        json!({"version": 1, "endpoint": node_endpoint, "agents_dir": agents}).to_string(),
    )
    .unwrap();
    (workspace, agents)
}

#[tokio::test]
async fn setup_and_first_acp_receiver_agree_on_peer_stream_settings() {
    let model = MockAnthropicService::spawn().await.unwrap();
    let (workspace, _) = pending_workspace(&model.base_url(), "stream-settings-agent");
    node_home::provision_streams(&workspace.home);
    node_home::enable_streams(&workspace.root);
    let services = workspace.root.join("unexpected-services");
    fs::write(
        workspace.config_home.join("runtime-profile.json"),
        r#"{"schemaVersion":1,"mode":"shared"}"#,
    )
    .unwrap();
    let record = workspace.home.join(".nexus/run/node.json");
    let original = fs::read(&record).unwrap();
    let flag = node_home::STREAM_EXPERIMENT.0;
    for disable in [false, true] {
        let binary = Path::new(env!("CARGO_BIN_EXE_scode"));
        let mut check = super::isolated_command(&workspace, binary);
        check.args(["setup", "--check", "--output-format", "json"]);
        // Launch outside the opted-in project. Startup preparation cannot
        // pin the launcher directory's defaults for the first ACP session.
        let mut acp = super::base_command(&workspace);
        acp.current_dir(&workspace.home).arg("acp");
        for cmd in [&mut check, &mut acp] {
            cmd.env("SCODE_SERVICE_ROOT", &services).env_remove(flag);
            if disable {
                cmd.env(flag, "0");
            }
        }
        let result = check.output().await.unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        let expected = if disable {
            assert_eq!(result.status.code(), Some(1), "{report}");
            assert_eq!(report["type"], "error", "{report}");
            let reason = report["error"].as_str().expect("JSON failure reason");
            assert!(reason.contains("experimental.vfsPeerStreams"), "{report}");
            "experimental.vfsPeerStreams"
        } else {
            assert!(result.status.success(), "{stderr}");
            assert_eq!(report["agent"]["name"], "stream-settings-agent");
            assert_eq!(report["agent"]["credential"], "missing");
            "ask the node owner to mint"
        };
        let mut client = super::stdio_client(acp);
        let sid = open_pending_node_session(&mut client, &workspace).await;
        set_session_mode(&mut client, &sid, "workspace-write").await;
        expect_tool_error(
            &mut client,
            "_sudocode/a2a/agent_list",
            json!({"sessionId":sid}),
            expected,
        )
        .await;
        client.shutdown().await;
        assert_eq!(fs::read(&record).unwrap(), original);
        assert!(!services.exists());
        node_home::assert_no_disk_mailboxes_below(&workspace.root);
    }
    workspace.cleanup();
}

#[tokio::test]
async fn a_configured_agent_loads_without_a_bundle_and_resolves_it_in_the_same_process() {
    const AGENT: &str = "pending-node-actor";
    let server = MockAnthropicService::spawn()
        .await
        .expect("start model spy");
    // Own the endpoint. A closed port can take longer to refuse a Windows
    // connection than the presence RPC's deadline. A listening socket with
    // no TLS responder lets us observe the dial and the deadline separately.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let (workspace, agents) = pending_workspace_on_node(&server.base_url(), AGENT, &endpoint);

    let mut client = spawn_stdio_client(&workspace);
    client
        .send_request("initialize", json!({"protocolVersion": 1}))
        .await;
    let (_, created) = client
        .send_request(
            "session/new",
            json!({
                "cwd": workspace.root, "mcpServers": [],
            }),
        )
        .await;
    assert!(
        created.get("error").is_none(),
        "ordinary session must load: {created}"
    );
    let peer = &created["result"]["_meta"]["sudocode"]["peer"];
    assert_eq!(peer["agent"], AGENT);
    assert_eq!(
        peer["namespace"], "node",
        "missing bundle is not disk: {created}"
    );
    assert!(peer["error"]
        .as_str()
        .is_some_and(|e| e.contains("ask the node owner to mint")));
    let sid = created["result"]["sessionId"].as_str().unwrap().to_string();
    set_session_mode(&mut client, &sid, "workspace-write").await;

    for (method, params) in [
        (
            "_sudocode/a2a/send",
            json!({"sessionId": sid, "to": "node-peer", "message": "BEFORE_BUNDLE_DISTINCT_OPERATION", "summary": "report the missing bundle"}),
        ),
        ("_sudocode/a2a/agent_list", json!({"sessionId": sid})),
    ] {
        expect_tool_error(&mut client, method, params, "ask the node owner to mint").await;
    }
    let pair_root = runtime::mailbox::local_pair_root_in(&workspace.config_home);
    assert!(
        !pair_root.exists(),
        "missing bundle must not create a disk namespace"
    );

    // Local fixture only: no live mint or daemon. Once these files exist, the
    // same loaded session must reach the actual node transport instead of
    // retaining a stale unavailable error or selecting disk.
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "no node dial before the bundle exists"
    );
    node_home::write_untrusted_credential(&agents, AGENT);
    let discovery = expect_tool_error(
        &mut client,
        "_sudocode/a2a/agent_list",
        json!({"sessionId": sid}),
        "agent presence unavailable: Call exceeded its transport deadline",
    )
    .await;
    let (connection, _) = listener
        .accept()
        .expect("the selected node received a dial");
    // Exercise a real connection failure on the same binding for send.
    drop(listener);
    drop(connection);
    let send = expect_tool_error(
        &mut client,
        "_sudocode/a2a/send",
        json!({"sessionId": sid, "to": "node-peer", "message": "AFTER_BUNDLE_DISTINCT_OPERATION", "summary": "reach the selected node transport"}),
        "connect",
    )
    .await;
    for content in [discovery, send] {
        assert!(
            !content.contains("ask the node owner to mint"),
            "stale binding: {content}"
        );
    }
    client.shutdown().await;
    assert!(!pair_root.exists(), "recovery must keep the node namespace");
    assert!(!workspace.root.join("conversations").exists());
    assert!(!workspace.root.join(".sudocode-inbox").exists());
    node_home::assert_no_disk_mailboxes_below(&workspace.root);
    assert_eq!(
        server
            .captured_requests()
            .await
            .iter()
            .filter(|r| r.path == "/v1/messages")
            .count(),
        0,
        "loading, errors and direct calls must not ask the model"
    );

    workspace.cleanup();
}

#[tokio::test]
async fn a_bundle_whose_issuance_is_unconfirmed_is_not_used() {
    const AGENT: &str = "joining-node-actor";
    let server = MockAnthropicService::spawn()
        .await
        .expect("start model spy");
    let (workspace, agents) = pending_workspace(&server.base_url(), AGENT);
    // The Box is still confirming this issuance: the bundle exists but must not
    // become the session's identity until the marker is gone.
    fs::create_dir_all(agents.join(AGENT)).unwrap();
    fs::write(
        agents.join(AGENT).join("credential.json"),
        json!({"agent": AGENT}).to_string(),
    )
    .unwrap();
    fs::write(runtime::nexus_mailbox::joining_marker(&agents, AGENT), "1").unwrap();

    let mut client = spawn_stdio_client(&workspace);
    client
        .send_request("initialize", json!({"protocolVersion": 1}))
        .await;
    let (_, created) = client
        .send_request(
            "session/new",
            json!({
                "cwd": workspace.root, "mcpServers": [],
            }),
        )
        .await;
    let peer = &created["result"]["_meta"]["sudocode"]["peer"];
    assert_eq!(peer["namespace"], "node", "{created}");
    assert!(
        peer["error"]
            .as_str()
            .is_some_and(|e| e.contains(runtime::nexus_mailbox::JOINING_CAUSE)),
        "an unconfirmed bundle must not be used: {created}"
    );

    workspace.cleanup();
}

/// A real CA-signed bundle arrives after the original receiver started. The
/// selected mailbox must recover in place, including inbound ACP delivery.
#[tokio::test]
#[ignore = "real TLS daemon; e2e/nexus-a2a/run.sh"]
async fn live_pending_node_recovers_send_and_the_original_receiver() {
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").expect("live node endpoint");
    let bundle = std::env::var("NEXUS_A2A_TEST_PENDING_CREDENTIAL")
        .expect("the harness's isolated pending actor bundle");
    let actor = runtime::nexus_mailbox::AgentCredential::load(&bundle)
        .expect("load the fixture actor")
        .agent;
    let observer = runtime::nexus_mailbox::AgentCredential::load(
        &std::env::var("NEXUS_A2A_TEST_CERT_DIR").expect("observer bundle"),
    )
    .expect("load observer");
    assert_ne!(actor, observer.agent);
    let observer_name = observer.agent.clone();
    let connection = runtime::nexus_mailbox::Config {
        endpoint: endpoint.clone(),
        agent: observer.agent,
        tls: observer.tls,
    }
    .connect()
    .expect("connect observer");
    let observer =
        runtime::mailbox::Mailbox::over_nexus_mtls(connection, &observer_name, "", "root");
    let model = MockAnthropicService::spawn().await.expect("model spy");
    let host_port = endpoint
        .split_once("://")
        .map_or(endpoint.as_str(), |(_, address)| address);
    let (workspace, agents) = pending_workspace_on_node(&model.base_url(), &actor, host_port);
    let mut client = spawn_stdio_client(&workspace);
    let original_pid = match &client.transport {
        Transport::Stdio { child, .. } => child.id(),
        Transport::WebSocket { .. } => unreachable!("stdio fixture"),
    };
    let sid = open_pending_node_session(&mut client, &workspace).await;
    set_session_mode(&mut client, &sid, "workspace-write").await;
    expect_tool_error(
        &mut client,
        "_sudocode/a2a/agent_list",
        json!({"sessionId": sid}),
        "ask the node owner to mint",
    )
    .await;

    // The fixture owner publishes complete PEMs before the manifest. No mint,
    // new scode process, session/load, prompt or receiver restart occurs here.
    publish_pending_node_bundle(&agents, &actor, Path::new(&bundle));

    // The newly created native SID already distinguishes this fixture run.
    let outgoing = format!("PENDING_NODE_SEND_{sid}");
    let (_, sent) = client
        .send_request(
            "_sudocode/a2a/send",
            json!({"sessionId": sid, "to": observer_name, "message": outgoing, "summary": "send after local bundle publication"}),
        )
        .await;
    assert!(sent.get("error").is_none(), "{sent}");
    assert_ne!(sent["result"]["isError"], true, "{sent}");
    let frames = observer
        .read_conversation(&actor)
        .expect("read real node append");
    assert_eq!(
        frames.iter().filter(|frame| frame.body == outgoing).count(),
        1
    );
    assert!(frames
        .iter()
        .filter(|frame| frame.body == outgoing)
        .all(|frame| frame.from == actor));
    assert_eq!(
        model
            .captured_requests()
            .await
            .iter()
            .filter(|request| request.path == "/v1/messages")
            .count(),
        0,
        "session startup, configuration recovery and direct send must not infer"
    );

    assert_original_pending_receiver(&mut client, &observer, &observer_name, &actor, &sid).await;
    if let Transport::Stdio { child, .. } = &client.transport {
        assert_eq!(child.id(), original_pid, "same process and native SID");
    }
    // Receiving a nonempty peer message may now run the normal mock-backed
    // autonomous turn. The zero-inference promise above concerns direct calls.
    client.shutdown().await;
    node_home::assert_no_disk_mailboxes_below(&workspace.root);
    workspace.cleanup();
}

#[tokio::test]
#[ignore = "fresh authenticated peer streams from e2e/nexus-a2a/run.sh"]
async fn live_streams_acp_pending_offer_and_handoff() {
    let actor = node_home::StreamActor::fixture("NEXUS_A2A_TEST_PENDING_CREDENTIAL");
    let peer = node_home::StreamActor::peer_fixture("NEXUS_A2A_TEST_CERT_DIR");
    assert_ne!(actor.name, peer.name);
    let model = MockAnthropicService::spawn().await.unwrap();
    let host = actor
        .endpoint
        .split_once("://")
        .map_or(actor.endpoint.as_str(), |(_, h)| h);
    let (workspace, agents) = pending_workspace_on_node(&model.base_url(), &actor.name, host);
    let path = workspace.home.join(".nexus/run/node.json");
    let legacy = fs::read(&path).unwrap();
    node_home::provision_streams(&workspace.home);
    let streams = fs::read(&path).unwrap();

    // Even a valid v2 record cannot silently select legacy progress with
    // the experiment off. No agent has a usable credential here yet.
    let mut disabled = spawn_stdio_client(&workspace);
    let id = open_pending_node_session(&mut disabled, &workspace).await;
    set_session_mode(&mut disabled, &id, "workspace-write").await;
    expect_tool_error(
        &mut disabled,
        "_sudocode/a2a/agent_list",
        json!({"sessionId": id}),
        "experimental.vfsPeerStreams",
    )
    .await;
    disabled.shutdown().await;

    let mut client = super::spawn_stdio_client_with_args_and_env(
        &workspace,
        &[],
        &[node_home::STREAM_EXPERIMENT],
    );
    super::negotiate_offers(&mut client, json!({"version":3})).await;
    let sid = super::open_direct_session(&mut client, &workspace.root).await;
    set_session_mode(&mut client, &sid, "workspace-write").await;
    let directory = json!({"sessionId": sid});
    expect_tool_error(
        &mut client,
        "_sudocode/a2a/agent_list",
        directory.clone(),
        "ask the node owner to mint",
    )
    .await;
    // A real v1 record arriving while this process waits for a credential
    // must not switch it to the register protocol.
    fs::write(&path, legacy).unwrap();
    publish_pending_node_bundle(&agents, &actor.name, &actor.bundle);
    expect_tool_error(
        &mut client,
        "_sudocode/a2a/agent_list",
        directory.clone(),
        "peer storage changed",
    )
    .await;
    fs::write(&path, streams).unwrap();

    let outbound = format!("OUTGOING-{sid}");
    let (_, sent) = client
        .send_request(
            "_sudocode/a2a/send",
            json!({"sessionId":sid,"to":peer.name,"message":outbound,"summary":"direct stream send"}),
        )
        .await;
    assert!(sent.get("error").is_none(), "{sent}");
    assert_ne!(sent["result"]["isError"], true, "{sent}");
    let observer = peer.mailbox();
    let log = observer.read_conversation(&actor.name).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].from, actor.name);
    assert_eq!(log[0].body, outbound);
    assert!(log[0].send_id.is_some());
    // Replay the original bytes from a second connection. If the tool
    // appended without a durable key, this would create another frame.
    actor.mailbox().send(log[0].clone()).unwrap();
    assert_eq!(observer.read_conversation(&actor.name).unwrap().len(), 1);

    let incoming = format!("OFFLINE-{}-END", "一条消息".repeat(240));
    observer
        .send(super::peer_envelope(&peer.name, &actor.name, &incoming))
        .unwrap();
    super::await_unread(&mut client, &sid).await;
    check_offer_redelivery(&mut client, &sid, &incoming).await;
    let (_, closed) = client.send_request("session/close", directory).await;
    assert!(closed.get("error").is_none(), "{closed}");
    actor.assert_handoff(&peer, 2);
    check_passive_hint(&actor, &peer, &observer, &workspace.root, &sid);
    if actor.endpoint == peer.endpoint {
        check_bound_peer(client, &workspace.root, &actor, &peer, &observer).await;
    } else {
        crash_before_commit(&mut client, &workspace, &actor, &peer).await;
    }
    assert!(model
        .captured_requests()
        .await
        .iter()
        .all(|r| r.path != "/v1/messages"));
    node_home::assert_no_disk_mailboxes_below(&workspace.root);
    workspace.cleanup();
    eprintln!("VFS_STREAM_ACP_HANDOFF_OK");
}

async fn check_offer_redelivery(client: &mut AcpTestClient, sid: &str, incoming: &str) {
    let offer = |ack: Vec<String>| {
        json!({
            "sessionId":sid,"threadId":"native-stream","maxBytes":8000,"ack":ack
        })
    };
    let method = "_sudocode/session/peer_offer";
    let (_, first) = client.send_request(method, offer(vec![])).await;
    let frame = &first["result"]["frames"][0];
    assert_eq!(frame["complete"], true, "{first}");
    let text = first["result"]["text"].as_str().unwrap();
    assert!(text.contains(incoming), "truncated peer offer");
    let tokens = super::offer_tokens(text, "ack");
    assert_eq!(tokens.len(), 1);
    let (_, retry) = client.send_request(method, offer(vec![])).await;
    let repeated = &retry["result"]["frames"][0];
    assert_eq!(repeated["redelivery"], true);
    assert_eq!(repeated["deliveryIds"], frame["deliveryIds"]);
    assert_eq!(repeated["frameId"], frame["frameId"]);
    let (_, committed) = client.send_request(method, offer(tokens)).await;
    assert_eq!(
        committed["result"]["commits"][0]["status"], "committed",
        "{committed}"
    );
    assert_eq!(committed["result"]["unread"], 0);
}

fn check_passive_hint(
    actor: &node_home::StreamActor,
    peer: &node_home::StreamActor,
    observer: &runtime::mailbox::Mailbox,
    root: &Path,
    sid: &str,
) {
    // Keep the winner of the final stream claim through the passive wait.
    // A fallback poll, timeout or transport error must not pass as a hint.
    let owner = actor.mixed_handoff(peer, 2, root);
    let contacts = owner.list_conversations().unwrap();
    assert!(contacts.contains(&peer.name));
    assert!(owner.unread_frames(&peer.name).unwrap().frames().is_empty());
    let wait = owner.prepare_wait(contacts, vec![peer.name.clone()]);
    let incoming = format!("ON-WATCH-{sid}");
    let record = super::peer_envelope(&peer.name, &actor.name, &incoming);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let parked = scope.spawn(move || wait.wait(&runtime::HookAbortSignal::new()));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!parked.is_finished());
        observer.send(record).unwrap();
        assert!(parked.join().unwrap(), "missing VFS change hint");
    });
    let elapsed = started.elapsed();
    let page = owner.unread_frames(&peer.name).unwrap();
    assert_eq!(page.start(), 2);
    assert_eq!(page.frames().len(), 1);
    let frame = &page.frames()[0];
    assert_eq!(frame.records()[0].envelope().body, incoming);
    assert_eq!(
        owner
            .commit_through(&peer.name, 2..frame.end(), frame.receipt())
            .unwrap(),
        runtime::mailbox::CommitOutcome::Committed
    );
    drop(owner);
    actor.assert_handoff(peer, 3);
    eprintln!("VFS_STREAM_PASSIVE_HINT_OK elapsed={elapsed:?}");
}

async fn check_bound_peer(
    mut client: AcpTestClient,
    root: &Path,
    actor: &node_home::StreamActor,
    peer: &node_home::StreamActor,
    observer: &runtime::mailbox::Mailbox,
) {
    let sid = super::open_direct_session(&mut client, root).await;
    set_session_mode(&mut client, &sid, "workspace-write").await;
    let body = format!("BOUND-PEER-{sid}");
    let (_, result) = client
        .send_request(
            "_sudocode/a2a/send",
            json!({"sessionId":sid,"to":format!("peer:{}",peer.name),"message":body,"summary":"scoped"}),
        )
        .await;
    assert_eq!(result["result"]["isError"], false, "{result}");
    let audit = super::assert_direct_host_audit(&result, &sid, &actor.name, Path::new(""), "send");
    assert_eq!(audit["requestedInputSha256"], audit["effectiveInputSha256"]);
    let frames = observer.read_conversation(&actor.name).unwrap();
    let sent = frames.last().unwrap();
    assert_eq!(sent.from, actor.name);
    assert_eq!(sent.to, peer.name);
    assert_eq!(sent.body, body);
    assert!(sent.send_id.is_some());
    actor.mailbox().send(sent.clone()).unwrap();
    assert_eq!(observer.read_conversation(&actor.name).unwrap(), frames);
    eprintln!("VFS_BOUND_PEER_OK registered=1 replay_appends=0");
    client.shutdown().await;
}

fn wall_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// A transport error is not a busy lease. Retry only confirmed contention
/// and never substitute a forced release for a dead owner's natural expiry.
async fn receive_after_crash(
    mailbox: &std::sync::Arc<runtime::mailbox::Mailbox>,
) -> (runtime::mailbox::MailboxReceiver, usize, Duration) {
    let start = std::time::Instant::now();
    let wall = wall_ms();
    let mut busy = 0;
    let mut slowest = Duration::ZERO;
    loop {
        let requested = start.elapsed();
        let claim = mailbox.try_receive();
        let answered = start.elapsed();
        slowest = slowest.max(answered.saturating_sub(requested));
        if busy == 0 || answered >= Duration::from_secs(58) || !matches!(claim, Ok(None)) {
            let granted = matches!(claim, Ok(Some(_)));
            eprintln!(
                "VFS_CRASH_CLAIM start_ms={wall} now_ms={} requested={requested:?} \
                 answered={answered:?} slowest={slowest:?} busy={busy} granted={granted}",
                wall_ms()
            );
        }
        if let Some(owner) = claim.unwrap() {
            assert!(answered < Duration::from_secs(60), "late lease grant");
            return (owner, busy, start.elapsed());
        }
        busy += 1;
        assert!(start.elapsed() < Duration::from_secs(60), "lease expired");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn crash_before_commit(
    client: &mut AcpTestClient,
    workspace: &TestWorkspace,
    actor: &node_home::StreamActor,
    peer: &node_home::StreamActor,
) {
    let opening = wall_ms();
    let sid = super::open_direct_session(client, &workspace.root).await;
    set_session_mode(client, &sid, "workspace-write").await;
    let first = format!("OFFERED-{sid}");
    let second = format!("OFFLINE-{sid}");
    let send = |body| {
        peer.mailbox()
            .send(super::peer_envelope(&peer.name, &actor.name, body))
            .unwrap();
    };
    send(&first);
    super::await_unread(client, &sid).await;
    let (_, offer) = client
        .send_request(
            "_sudocode/session/peer_offer",
            json!({"sessionId":sid,"threadId":"crash","maxBytes":8000}),
        )
        .await;
    let frame = &offer["result"]["frames"][0];
    assert_eq!(frame["complete"], true, "{offer}");
    let text = offer["result"]["text"].as_str().unwrap();
    assert!(text.contains(&first));
    let id = frame["deliveryIds"][0].as_str().unwrap();
    assert_ne!(id.len(), 0);

    // Reuse the identity on the other node, while the child is still alive.
    let remote = actor.via(peer);
    let mailbox = std::sync::Arc::new(remote.mailbox());
    assert!(mailbox.try_receive().unwrap().is_none());
    let Transport::Stdio { child, .. } = &mut client.transport else {
        panic!("expected an isolated stdio child");
    };
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    eprintln!(
        "VFS_CRASH_EXIT opening_ms={opening} exited_ms={}",
        wall_ms()
    );
    send(&second);
    let (owner, busy, elapsed) = receive_after_crash(&mailbox).await;
    assert!(busy > 0, "expected contention after the crash");
    for (start, body) in [(3, first), (4, second)] {
        let page = owner.unread_frames(&peer.name).unwrap();
        assert_eq!(page.start(), start);
        assert_eq!(page.frames().len(), 1);
        let frame = &page.frames()[0];
        assert_eq!(frame.end(), start + 1);
        assert_eq!(frame.records().len(), 1);
        let record = &frame.records()[0];
        assert_eq!(record.envelope().body, body);
        assert_eq!(record.delivery_id() == id, start == 3);
        if start == 3 {
            // Keep this proof past the original 30-second grant with no
            // foreground RPC. Only the receiver worker can renew its seat.
            let held = std::time::Instant::now();
            tokio::time::sleep(Duration::from_secs(31)).await;
            assert!(owner.is_valid(), "renewal lost the uncommitted offer");
            let contender = std::sync::Arc::new(actor.mailbox());
            assert!(contender.try_receive().unwrap().is_none());
            eprintln!("VFS_RENEWED_EXCLUSIVE position=3 held={:?}", held.elapsed());
        }
        assert_eq!(
            owner
                .commit_through(&peer.name, start..frame.end(), frame.receipt())
                .unwrap(),
            runtime::mailbox::CommitOutcome::Committed
        );
    }
    drop(owner);
    actor.assert_handoff(peer, 5);
    eprintln!("VFS_CRASH_BEFORE_COMMIT_OK position=5 busy={busy} elapsed={elapsed:?}");
}

fn fill_receiver(actor: &node_home::StreamActor) -> Vec<String> {
    use node_home::StreamActor;
    use runtime::mailbox::CommitOutcome;

    let manifest = fs::read_to_string(std::env::var("NEXUS_A2A_SCAN_BUNDLES").unwrap()).unwrap();
    let mut senders = std::collections::BTreeMap::new();
    for bundle in manifest.lines() {
        let name = runtime::nexus_mailbox::AgentCredential::load(bundle)
            .unwrap()
            .agent;
        let sender = StreamActor {
            name: name.clone(),
            bundle: bundle.into(),
            endpoint: actor.endpoint.clone(),
        };
        assert!(senders.insert(name, sender).is_none());
    }
    assert_eq!(senders.len(), 130);
    let send = |name: &str, body: &str| {
        senders[name]
            .mailbox()
            .send(super::peer_envelope(name, &actor.name, body))
            .unwrap();
    };
    for name in senders.keys() {
        send(name, "initial");
    }
    let mailbox = std::sync::Arc::new(actor.mailbox());
    let owner = mailbox.try_receive().unwrap().unwrap();
    let contacts = owner.list_conversations().unwrap();
    assert_eq!(contacts.len(), 130);
    let hot = &contacts[0];
    send(hot, "second");
    send(hot, "third");
    send(hot, "fourth");
    send(hot, "fifth");
    send(&contacts[1], "another hot successor");

    // Control: directory-first reads refill the same vacancy twice. The
    // waiting contacts never obtain a proof even though progress is made.
    for start in 0..=2 {
        let mut receipt = None;
        for (i, name) in contacts.iter().enumerate() {
            let page = owner.inspect_unread(name).unwrap();
            if i < 128 {
                let page = page.unwrap();
                assert_eq!(page.start(), if i == 0 { start } else { 0 });
                assert_eq!(page.frames().len(), 1);
                if name == hot {
                    receipt = page.frames()[0].receipt().cloned();
                }
            } else {
                assert!(page.is_none());
            }
        }
        if start < 2 {
            assert_eq!(
                owner
                    .commit_through(hot, start..start + 1, receipt.as_ref())
                    .unwrap(),
                CommitOutcome::Committed
            );
        }
    }
    drop(owner);
    eprintln!("VFS_DIRECTORY_FIRST_CONTROL refills=2 deferred=2");
    contacts
}

/// Fill the actual proof table, then exercise both directory-first reads
/// and the serial inventories used by the real ACP worker.
#[tokio::test]
#[ignore = "requires the isolated founder and 130 authenticated senders"]
async fn live_streams_fair_admission() {
    let actor = node_home::StreamActor::fixture("NEXUS_A2A_SCAN_OWNER");
    let contacts = fill_receiver(&actor);
    let model = MockAnthropicService::spawn().await.unwrap();
    let host = actor.endpoint.split_once("://").unwrap().1;
    let (workspace, agents) = pending_workspace_on_node(&model.base_url(), &actor.name, host);
    node_home::provision_streams(&workspace.home);
    publish_pending_node_bundle(&agents, &actor.name, &actor.bundle);
    let (mut client, url) =
        super::spawn_ws_client_with_env(&workspace, &[node_home::STREAM_EXPERIMENT]).await;
    super::negotiate_offers(&mut client, json!({"version":3})).await;
    let sid = super::open_direct_session(&mut client, &workspace.root).await;
    let mut request = json!({"sessionId":sid,"threadId":"scan","maxBytes":131_072});
    let mut retained = None;
    for step in 0..=2 {
        let (_, response) = client
            .send_request("_sudocode/session/peer_offer", request.clone())
            .await;
        let result = &response["result"];
        assert_eq!(result["unread"], 128, "{response}");
        let frames = result["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 128);
        for (frame, name) in frames.iter().zip(&contacts[step..step + 128]) {
            assert_eq!(frame["conversation"], name.as_str());
            assert_eq!(frame["complete"], true);
        }
        let stable = &frames[2 - step];
        let identity = (stable["deliveryIds"].clone(), stable["ackToken"].clone());
        if let Some(original) = retained.replace(identity.clone()) {
            assert_eq!(original, identity);
            assert_eq!(stable["redelivery"], true);
            assert_eq!(result["commits"][0]["status"], "committed");
        }
        let token = frames[0]["ackToken"].as_str().unwrap();
        request["ack"] = json!([token]);
    }
    // Open a second route on this worker before closing the first. All
    // 128 pending proofs belong to contacts excluded by the new route.
    let mut next = super::connect_ws_client(&url, None).await;
    super::negotiate_offers(&mut next, json!({"version":3,"peers":[contacts[0]]})).await;
    let next_sid = super::open_direct_session(&mut next, &workspace.root).await;
    let scoped = json!({"sessionId":next_sid,"threadId":"restricted","maxBytes":8000});
    let method = "_sudocode/session/peer_offer";
    let (_, denied) = next.send_request(method, scoped.clone()).await;
    assert_eq!(denied["error"]["data"]["reason"], "binding_mismatch");
    let (_, closed) = client
        .send_request("session/close", json!({"sessionId":sid}))
        .await;
    assert!(closed.get("error").is_none(), "{closed}");
    super::await_unread(&mut next, &next_sid).await;
    let (_, limited) = next.send_request(method, scoped).await;
    let view = &limited["result"];
    assert_eq!(view["unread"], 1, "{limited}");
    assert_eq!(view["frames"][0]["conversation"], contacts[0]);
    assert!(view["text"].as_str().unwrap().contains("fourth"));
    let (_, closed) = next
        .send_request("session/close", json!({"sessionId":next_sid}))
        .await;
    assert!(closed.get("error").is_none(), "{closed}");
    next.shutdown().await;
    client.shutdown().await;
    let mailbox = std::sync::Arc::new(actor.mailbox());
    let owner = mailbox.try_receive().unwrap().unwrap();
    for (index, expected) in [(0, 3), (1, 1), (2, 0), (128, 0), (129, 0)] {
        let page = owner.unread_frames(&contacts[index]).unwrap();
        assert_eq!(page.start(), expected);
        assert_eq!(page.frames().len(), 1);
    }
    drop(owner);
    node_home::assert_no_disk_mailboxes_below(&workspace.root);
    workspace.cleanup();
    eprintln!("VFS_ADMISSION_OK contacts=130 held=128 deferred=2 scoped=1");
}

/// Only native host history is scripted. Node authentication, ACP, wake
/// delivery, receipt matching and cursor handoff all use production code.
#[tokio::test]
#[ignore = "requires the SDK test bundle and two fresh authenticated stream actors"]
async fn live_streams_host_consumption() {
    let model = MockAnthropicService::spawn().await.unwrap();
    let codex = node_home::StreamActor::fixture("NEXUS_A2A_TEST_CODEX_CREDENTIAL");
    let claude = node_home::StreamActor::peer_fixture("NEXUS_A2A_TEST_CLAUDE_CREDENTIAL");
    let provision = |actor: &node_home::StreamActor| {
        let host = actor
            .endpoint
            .split_once("://")
            .map_or(actor.endpoint.as_str(), |(_, h)| h);
        let (workspace, agents) = pending_workspace_on_node(&model.base_url(), &actor.name, host);
        node_home::provision_streams(&workspace.home);
        node_home::enable_streams(&workspace.root);
        publish_pending_node_bundle(&agents, &actor.name, &actor.bundle);
        let config = json!({
            "actor": actor.name, "workspace": workspace.root,
            "env": {
                "SUDO_CODE_CONFIG_HOME": workspace.config_home,
                "HOME": workspace.home, "USERPROFILE": workspace.home,
                "SCODE_LOG_PATH": workspace.log_path(),
            }
        });
        (workspace, config)
    };
    let (left, codex_config) = provision(&codex);
    let (right, claude_config) = provision(&claude);
    let mut acp = super::command_for(&left, "sonnet", "workspace-write");
    acp.arg("acp");
    let command = acp.as_std();
    let argv: Vec<_> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_str().unwrap())
        .collect();
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../sdk/typescript/dist/testing/streamHostIntegration.cjs");
    assert!(script.is_file(), "build the SDK test bundle first");
    let (flag, _) = node_home::STREAM_EXPERIMENT;
    let pair = json!({"scodeArgv":argv, "codex":codex_config, "claude":claude_config}).to_string();
    let status = super::isolated_command(&left, Path::new("node"))
        .arg(&script)
        .arg(&pair)
        .env_remove(flag)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "SDK host pair exited with {status}");
    codex.assert_handoff(&claude, 2);
    claude.assert_handoff(&codex, 2);
    eprintln!("VFS_STREAM_SETTINGS_HOSTS_OK codex=2 claude=2");
    // CI can join the same real streams with two stock native hosts. A
    // second handoff must observe exactly two new frames and no unread tail.
    let advanced = if let Some(config) = std::env::var_os("SCODE_NATIVE_PAIR_CONFIG") {
        check_native_pair(&left, &codex, &claude, &pair, &config).await;
        8
    } else {
        3
    };
    let status = super::isolated_command(&left, Path::new("node"))
        .arg(&script)
        .arg(&pair)
        .arg("ack-presentation")
        .env_remove(flag)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "ACK presentation exited with {status}");
    codex.assert_handoff(&claude, advanced);
    claude.assert_handoff(&codex, advanced);
    eprintln!("VFS_ACK_PRESENTATION_OK position={advanced}");
    assert!(model
        .captured_requests()
        .await
        .iter()
        .all(|r| r.path != "/v1/messages"));
    for workspace in [left, right] {
        node_home::assert_no_disk_mailboxes_below(&workspace.root);
        workspace.cleanup();
    }
    eprintln!("VFS_STREAM_HOST_CONSUMPTION_OK");
}

async fn check_native_pair(
    left: &TestWorkspace,
    codex: &node_home::StreamActor,
    claude: &node_home::StreamActor,
    pair: &str,
    config: &std::ffi::OsStr,
) {
    let (flag, value) = node_home::STREAM_EXPERIMENT;
    let runner = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../sdk/typescript/test/fixtures/nativeHostPair.cjs");
    let exchange = |scenario: &'static str, position: u64| {
        let runner = &runner;
        async move {
            let proof = left.root.join(format!("{scenario}-acp-exit.json"));
            let status = super::isolated_command(left, Path::new("node"))
                .arg(runner)
                .arg(config)
                .arg(pair)
                .arg(&proof)
                .arg(scenario)
                .env(flag, value)
                .status()
                .await
                .unwrap();
            assert!(status.success(), "{scenario} exited with {status}");
            codex.assert_handoff(claude, position);
            let exit: Value = serde_json::from_slice(&fs::read(proof).unwrap()).unwrap();
            let code = exit["exitCode"].as_u64().unwrap();
            if code != 0 {
                // Only a witnessed abnormal exit permits the crash path.
                // Never steal the lease or treat an RPC error as busy.
                let mailbox = std::sync::Arc::new(claude.mailbox());
                let (owner, busy, elapsed) = receive_after_crash(&mailbox).await;
                drop(owner);
                eprintln!("VFS_NATIVE_CRASH_RECOVERY exit={code} busy={busy} elapsed={elapsed:?}");
            }
            claude.assert_handoff(codex, position);
        }
    };
    exchange("host-pair", 4).await;
    eprintln!("VFS_NATIVE_HOST_HANDOFF_OK positions=4,4");

    // No receiver for Claude is running. The native Codex model must
    // discover the offline peer and append once through its two MCP tools.
    let proof = left.root.join("codex-model-send.json");
    let status = super::isolated_command(left, Path::new("node"))
        .arg(&runner)
        .arg(config)
        .arg(pair)
        .arg(&proof)
        .arg("host-tools")
        .env(flag, value)
        .status()
        .await
        .unwrap();
    assert!(status.success(), "native model send exited with {status}");
    let sent: Value = serde_json::from_slice(&fs::read(proof).unwrap()).unwrap();
    codex.assert_handoff(claude, 5);
    let mailbox = std::sync::Arc::new(claude.mailbox());
    let owner = mailbox.try_receive().unwrap().unwrap();
    let page = owner.unread_frames(&codex.name).unwrap();
    assert_eq!(page.start(), 4);
    assert_eq!(page.frames().len(), 1);
    let frame = &page.frames()[0];
    assert_eq!(frame.end(), 5);
    assert_eq!(frame.records().len(), 1);
    let envelope = frame.records()[0].envelope();
    assert_eq!(envelope.from, codex.name);
    assert_eq!(envelope.to, claude.name);
    assert_eq!(envelope.body, sent["message"].as_str().unwrap());
    assert_eq!(
        owner
            .commit_through(&codex.name, 4..frame.end(), frame.receipt())
            .unwrap(),
        runtime::mailbox::CommitOutcome::Committed
    );
    drop(owner);
    claude.assert_handoff(codex, 5);
    eprintln!("VFS_NATIVE_CODEX_TOOLS_OK positions=5,5");

    // This time both original sessions stay attached while their models
    // call send. No observer reads the mailbox until both hosts exit.
    exchange("host-roundtrip", 7).await;
    eprintln!("VFS_NATIVE_ROUNDTRIP_OK positions=7,7 submissions=1");
}

fn publish_pending_node_bundle(agents: &Path, actor: &str, bundle: &Path) {
    let destination = agents.join(actor);
    fs::create_dir_all(&destination).unwrap();
    for entry in fs::read_dir(bundle).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() && entry.file_name() != "credential.json" {
            fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
        }
    }
    fs::copy(
        bundle.join("credential.json"),
        destination.join("credential.json"),
    )
    .unwrap();
}

async fn open_pending_node_session(
    client: &mut AcpTestClient,
    workspace: &TestWorkspace,
) -> String {
    client
        .send_request("initialize", json!({"protocolVersion": 1}))
        .await;
    let (_, created) = client
        .send_request(
            "session/new",
            json!({"cwd": workspace.root, "mcpServers": []}),
        )
        .await;
    assert!(created.get("error").is_none(), "{created}");
    assert_eq!(
        created["result"]["_meta"]["sudocode"]["peer"]["namespace"],
        "node"
    );
    let sid = created["result"]["sessionId"].as_str().unwrap().to_string();
    sid
}

async fn assert_original_pending_receiver(
    client: &mut AcpTestClient,
    observer: &runtime::mailbox::Mailbox,
    observer_name: &str,
    actor: &str,
    sid: &str,
) {
    let incoming = format!("PENDING_NODE_RECEIVE_{sid}");
    observer
        .send(runtime::agent_mailbox::MailboxEnvelope {
            send_id: None,
            delivery: runtime::turn_input::InputDelivery::Steer,
            from: observer_name.to_owned(),
            to: actor.to_owned(),
            body: incoming.clone(),
            summary: Some("exercise the original pending receiver".into()),
            timestamp: 0,
            color: None,
            kind: runtime::agent_mailbox::kinds::MESSAGE.to_string(),
            request_id: None,
        })
        .expect("append incoming frame on real node");
    let (_, notification) = client
        .recv_until(Duration::from_secs(15), |message| {
            message["method"] == "session/update"
                && message["params"]["sessionId"] == sid
                && message["params"]["update"]["sessionUpdate"] == "user_message_chunk"
                && message["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(&incoming))
        })
        .await
        .unwrap_or_else(|seen| {
            panic!("original receiver never delivered the node frame: {seen:?}")
        });
    assert_eq!(
        notification["params"]["_meta"]["sudocode"]["a2a"]["from"],
        observer_name
    );
}
