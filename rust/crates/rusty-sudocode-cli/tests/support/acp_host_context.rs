//! Exercise the actual ACP process and provider request bodies on both transports.
use super::*;

const METHOD: &str = "_sudocode/session/host_context";
const A: &str = "Reviewed business revision A: revenue uses order date.";
const B: &str = "Reviewed business revision B: revenue uses shipment date.";

fn without_cache_markers(mut messages: Vec<Value>) -> Vec<Value> {
    for message in &mut messages {
        if let Some(blocks) = message["content"].as_array_mut() {
            for block in blocks {
                if let Some(object) = block.as_object_mut() {
                    // Only provider checkpoint metadata moves with the request.
                    // Keep every role, content field and nested tool argument.
                    object.remove("cache_control");
                }
            }
        }
    }
    messages
}

async fn context_request(client: &mut AcpTestClient, session: &str) -> Value {
    let (_, request) = client
        .recv_until(RECV_TIMEOUT, |value| value["method"] == METHOD)
        .await
        .expect("engine must resolve context before model work");
    assert_eq!(request["params"]["sessionId"], session);
    assert!(request["id"].is_string() || request["id"].is_number());
    let (_, status) = client
        .send_request("_sudocode/session/status", json!({"sessionId": session}))
        .await;
    assert_eq!(
        status["result"]["foreground"],
        json!({"state": "running"}),
        "host context waits remain queryable work, not user input: {status}"
    );
    request
}

async fn answer_context(client: &mut AcpTestClient, request: Value, text: &str) {
    client
        .send_raw(&json!({
            "jsonrpc": "2.0", "id": request["id"],
            "result": { "appendSystemPrompt": text },
        }))
        .await;
}

fn submission(session: &str, id: &str) -> Value {
    json!({
        "sessionId": session, "action": "submit", "clientId": id, "delivery": "queue",
        "content": [{"type": "text", "text": format!("{SCENARIO_PREFIX}streaming_text {id}")}],
    })
}

async fn input_finished(client: &mut AcpTestClient, kind: &str) {
    client
        .recv_until(RECV_TIMEOUT, |value| {
            value["method"] == "_sudocode/session/input_update"
                && value["params"]["update"]["kind"] == kind
        })
        .await
        .expect("input must reach its terminal outcome");
}

async fn resolve_queued_contexts(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    session: &str,
) -> Value {
    client
        .send_request_no_wait("_sudocode/session/input", submission(session, "first-turn"))
        .await;
    let first_context = context_request(client, session).await;
    let (_, queued) = client
        .send_request(
            "_sudocode/session/input",
            submission(session, "queued-turn"),
        )
        .await;
    assert!(queued.get("error").is_none(), "{queued}");
    assert!(
        server.captured_requests().await.is_empty(),
        "no model request before host resolution"
    );
    answer_context(client, first_context, A).await;

    let second_context = context_request(client, session).await;
    let first = server.captured_requests().await;
    assert_eq!(
        first.len(),
        1,
        "queued input waits for its own current context"
    );
    let body: Value = serde_json::from_str(&first[0].raw_body).unwrap();
    let fixed_system = body["system"].clone();
    let first_messages = without_cache_markers(body["messages"].as_array().unwrap().clone());
    assert!(!fixed_system.to_string().contains(A));
    assert!(body["messages"].to_string().contains(A));
    assert!(!body["system"]
        .to_string()
        .contains("INITIAL_CONTEXT_MUST_BE_REPLACED"));
    answer_context(client, second_context, B).await;
    input_finished(client, "turn_complete").await;
    let requests = server.captured_requests().await;
    assert_eq!(requests.len(), 2);
    let body: Value = serde_json::from_str(&requests[1].raw_body).unwrap();
    assert_eq!(
        body["system"], fixed_system,
        "host changes keep the system prefix"
    );
    let next_messages = without_cache_markers(body["messages"].as_array().unwrap().clone());
    assert!(
        next_messages.starts_with(&first_messages),
        "provider history prefix changed: first={} next={}",
        serde_json::to_string(&first_messages).unwrap(),
        body["messages"]
    );
    assert!(body["messages"].to_string().contains(B));
    assert!(
        body["messages"].to_string().contains("first-turn"),
        "history survives the refresh"
    );
    assert!(body["messages"].to_string().contains("queued-turn"));

    fixed_system
}

async fn reject_and_retry_context(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    session: &str,
    fixed_system: &Value,
) {
    client
        .send_request_no_wait(
            "_sudocode/session/input",
            submission(session, "denied-turn"),
        )
        .await;
    let denied = context_request(client, session).await;
    client
        .send_raw(&json!({"jsonrpc":"2.0", "id":denied["id"],
        "error":{"code":-32603, "message":"model read permission revoked"}}))
        .await;
    input_finished(client, "error").await;
    assert_eq!(
        server.captured_requests().await.len(),
        2,
        "no fallback to stale context"
    );
    let (_, recalled) = client
        .send_request(
            "_sudocode/session/input",
            json!({
                "sessionId": session, "action": "recall",
            }),
        )
        .await;
    assert_eq!(
        recalled["result"]["recalled"][0]["clientId"], "denied-turn",
        "failed input remains owned by its author"
    );

    let (_, retry_receipt) = client
        .send_request("_sudocode/session/input", submission(session, "retry-turn"))
        .await;
    assert_eq!(retry_receipt["result"]["state"]["paused"], true);
    client
        .send_request_no_wait(
            "_sudocode/session/input",
            json!({
                "sessionId":session, "action":"flush",
            }),
        )
        .await;
    let retry = context_request(client, session).await;
    answer_context(client, retry, B).await;
    input_finished(client, "turn_complete").await;
    let requests = server.captured_requests().await;
    assert_eq!(requests.len(), 3);
    let body: Value = serde_json::from_str(&requests[2].raw_body).unwrap();
    assert_eq!(&body["system"], fixed_system);
    assert_eq!(
        body["messages"].to_string().matches(B).count(),
        1,
        "identical context must not append another snapshot"
    );
    assert!(!body["messages"].to_string().contains("denied-turn"));
    assert!(body["messages"].to_string().contains("first-turn"));
}

async fn restore_and_check_context_scope(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    workspace: &TestWorkspace,
    session: &str,
    fixed_system: &Value,
) {
    let (_, loaded) = client
        .send_request(
            "session/load",
            json!({
                "sessionId":session, "cwd":workspace.root.to_string_lossy(), "mcpServers":[],
                "_meta":{"sudocode":{"hostContext":{"version":1}, "appendSystemPrompt": B}},
            }),
        )
        .await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    let resumed = client.send_request_no_wait("session/prompt", json!({
        "sessionId":session, "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}streaming_text resumed-turn")}],
    })).await;
    let context = context_request(client, session).await;
    answer_context(client, context, A).await;
    let (_, completed) = client
        .recv_until(RECV_TIMEOUT, |value| value["id"] == resumed)
        .await
        .unwrap();
    assert!(completed.get("error").is_none(), "{completed}");
    let requests = server.captured_requests().await;
    let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
    assert_eq!(
        &body["system"], fixed_system,
        "resume preserves the fixed prefix"
    );
    assert_eq!(
        body["messages"].to_string().matches(A).count(),
        2,
        "resumed current context is appended after the previous revision"
    );
    assert!(body["messages"].to_string().contains("queued-turn"));

    let plain = session_id_of(&session_new_with_meta(client, &workspace.root, json!({})).await);
    let body = last_model_request_after_prompt(client, server, &plain, "unrelated").await;
    assert!(
        !body.contains(A) && !body.contains(B),
        "provider is scoped to its session"
    );
    for value in [json!(true), json!({"version":2}), json!({"version":"1"})] {
        let invalid =
            session_new_with_meta(client, &workspace.root, json!({"hostContext":value})).await;
        assert_eq!(invalid["error"]["code"], -32602);
    }
}

async fn verify_host_context_cancellation(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    workspace: &TestWorkspace,
) {
    let session = session_id_of(
        &session_new_with_meta(
            client,
            &workspace.root,
            json!({"hostContext": {"version": 1}}),
        )
        .await,
    );
    let initial_requests = server.captured_requests().await.len();
    let prompt = client
        .send_request_no_wait(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text",
                "text": format!("{SCENARIO_PREFIX}streaming_text cancelled-host-context")}]}),
        )
        .await;
    let cancelled_request = context_request(client, &session).await;
    client
        .send_raw(&json!({"jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": session}}))
        .await;
    client
        .recv_until(RECV_TIMEOUT, |value| value["id"] == prompt)
        .await
        .expect("cancel must finish an unanswered host context request");
    let (_, status) = client
        .send_request("_sudocode/session/status", json!({"sessionId": session}))
        .await;
    assert_eq!(status["result"]["foreground"], json!({"state": "idle"}));
    assert_eq!(server.captured_requests().await.len(), initial_requests);
    answer_context(client, cancelled_request, "STALE_CANCELLED_CONTEXT").await;

    let next = client
        .send_request_no_wait(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text",
                "text": format!("{SCENARIO_PREFIX}streaming_text fresh-after-cancel")}]}),
        )
        .await;
    let current_request = context_request(client, &session).await;
    answer_context(client, current_request, "FRESH_CONTEXT_AFTER_CANCEL").await;
    let (_, completed) = client
        .recv_until(RECV_TIMEOUT, |value| value["id"] == next)
        .await
        .expect("a new turn must complete after host context cancellation");
    assert_eq!(completed["result"]["stopReason"], "end_turn", "{completed}");
    let requests = server.captured_requests().await;
    assert_eq!(requests.len(), initial_requests + 1);
    let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
    assert!(body["messages"]
        .to_string()
        .contains("FRESH_CONTEXT_AFTER_CANCEL"));
    assert!(!body.to_string().contains("STALE_CANCELLED_CONTEXT"));
    assert!(!body["messages"]
        .to_string()
        .contains("cancelled-host-context"));
}

async fn verify_context_refresh_preserves_questions(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    workspace: &TestWorkspace,
) {
    let session = session_id_of(
        &session_new_with_meta(
            client,
            &workspace.root,
            json!({"hostContext": {"version": 1}}),
        )
        .await,
    );
    set_permission_mode(client, &session, "allow").await;
    for (index, context) in [A, B].into_iter().enumerate() {
        let answer = format!("HOST_CONTEXT_QUESTION_ANSWER_{index}");
        let calls = json!([{
            "id": format!("context-question-{index}"), "name": "AskUserQuestion",
            "input": {"questions":[{"id":"q1","prompt":format!("Question after context refresh {index}")}]},
        }]);
        let prompt = client
            .send_request_no_wait(
                "session/prompt",
                json!({
                    "sessionId": session, "prompt": [{"type": "text",
                        "text": format!("{SCENARIO_PREFIX}tool_concurrency TOOL_BATCH:{calls}")}],
                }),
            )
            .await;
        let request = context_request(client, &session).await;
        answer_context(client, request, context).await;
        let (_, question) = client
            .recv_until(RECV_TIMEOUT, |value| {
                is_server_request(value, "_scode/ask_user_question")
            })
            .await
            .expect("runtime rebuilding must retain the current turn's question bridge");
        let (_, status) = client
            .send_request("_sudocode/session/status", json!({"sessionId": session}))
            .await;
        assert_eq!(
            status["result"]["foreground"],
            json!({"state": "awaiting_input", "waiting_for": "question"})
        );
        client
            .send_raw(&json!({"jsonrpc": "2.0", "id": question["id"],
                "result": {"answers": [{"id": "q1", "value": answer, "label": answer}]},
            }))
            .await;
        let (_, completed) = client
            .recv_until(RECV_TIMEOUT, |value| is_response_to(value, prompt))
            .await
            .expect("the live answer must complete the original turn");
        assert_eq!(completed["result"]["stopReason"], "end_turn", "{completed}");
        let requests = server.captured_requests().await;
        let request = requests
            .iter()
            .rev()
            .find(|request| !request.path.contains("count_tokens"))
            .unwrap();
        let body: Value = serde_json::from_str(&request.raw_body).unwrap();
        assert!(body["messages"].to_string().contains(context));
        assert!(!body["system"].to_string().contains(context));
        assert!(body["messages"].to_string().contains(&answer));
        if index == 1 {
            assert!(!body["system"].to_string().contains(A));
        }
        let (_, status) = client
            .send_request("_sudocode/session/status", json!({"sessionId": session}))
            .await;
        assert_eq!(status["result"]["foreground"], json!({"state": "idle"}));
    }
}

#[tokio::test]
async fn acp_host_context_refreshes_queued_turns_and_fails_closed() {
    for is_websocket in [false, true] {
        let server = MockAnthropicService::spawn().await.unwrap();
        let workspace = TestWorkspace::new("live-host-context");
        workspace.create();
        workspace.write_sudocode_json(&server.base_url());
        let mut client = if is_websocket {
            spawn_ws_client(&workspace).await
        } else {
            spawn_stdio_client(&workspace)
        };
        let (_, initialized) = client
            .send_request("initialize", json!({"protocolVersion": 1}))
            .await;
        assert_eq!(
            initialized["result"]["_meta"]["sudocode"]["hostContext"]["version"],
            1
        );
        assert_eq!(
            initialized["result"]["_meta"]["sudocode"]["runtimeStatus"]["version"],
            1
        );
        let response = session_new_with_meta(
            &mut client,
            &workspace.root,
            json!({
                "appendSystemPrompt": "INITIAL_CONTEXT_MUST_BE_REPLACED",
                "hostContext": {"version": 1},
            }),
        )
        .await;
        let session = session_id_of(&response);

        let fixed_system = resolve_queued_contexts(&mut client, &server, &session).await;
        reject_and_retry_context(&mut client, &server, &session, &fixed_system).await;
        restore_and_check_context_scope(&mut client, &server, &workspace, &session, &fixed_system)
            .await;
        verify_host_context_cancellation(&mut client, &server, &workspace).await;
        verify_context_refresh_preserves_questions(&mut client, &server, &workspace).await;
        client.shutdown().await;
        workspace.cleanup();
    }
}

// Hold a real turn at the host-context boundary. A wire submit can reuse
// the public spelling of a peer ID, but cannot accept or recall that input.
async fn check_peer_admission(client: &mut AcpTestClient, session: &str, peer_id: &str) {
    const INPUT: &str = "_sudocode/session/input";
    let (_, submitted) = client
        .send_request(INPUT, submission(session, peer_id))
        .await;
    let receipt = &submitted["result"];
    let pending = receipt["state"]["pending"]
        .as_array()
        .expect("pending inputs");
    assert_eq!(pending.len(), 2, "{submitted}");
    assert_eq!(pending[0]["source"], "peer");
    assert_eq!(pending[1]["source"], "human");
    assert!(pending.iter().all(|input| input["clientId"] == peer_id));
    assert_ne!(pending[0]["id"], receipt["id"]);
    assert_eq!(pending[1]["id"], receipt["id"]);
    let (_, retry) = client
        .send_request(INPUT, submission(session, peer_id))
        .await;
    assert_eq!(retry["result"]["id"], receipt["id"], "one human admission");
    let (_, recalled) = client
        .send_request(INPUT, json!({"sessionId":session,"action":"recall"}))
        .await;
    assert_eq!(recalled["result"]["recalled"].as_array().unwrap().len(), 1);
    assert_eq!(recalled["result"]["state"]["pending"], json!([pending[0]]));
    let (_, forged) = client
        .send_request(
            INPUT,
            json!({
                "sessionId": session, "action": "confirm_commit",
                "id": pending[0]["id"], "clientId": peer_id, "source": "peer"
            }),
        )
        .await;
    assert!(
        forged.get("error").is_some(),
        "no wire authority to confirm a peer"
    );
}

async fn commit_peer_with_context(
    client: &mut AcpTestClient,
    session: &str,
    expected: &str,
    request: Value,
) {
    answer_context(client, request, A).await;
    let (_, committed) = client
        .recv_until(RECV_TIMEOUT, |value| {
            value["method"] == "_sudocode/session/input_update"
                && value["params"]["update"]["kind"] == "committed"
        })
        .await
        .expect("a durable peer input");
    assert_eq!(committed["params"]["sessionId"], session);
    let update = &committed["params"]["update"];
    assert_eq!(update["source"], "peer");
    assert_eq!(update["clientId"], expected);
    input_finished(client, "turn_complete").await;
}

/// Default ACP ownership must distinguish two identical legacy records just as
/// the explicit v2 and v3 consumers do. No model call before host admission.
#[tokio::test]
async fn acp_native_peer_commit_is_bound_to_the_record_and_origin() {
    use std::io::Write;
    const AGENT: &str = "native-input-receiver";
    const PEER: &str = "native-input-sender";
    const MARKER: &str = "LEGACY-RECORD-ORIGIN-4681";
    let server = MockAnthropicService::spawn().await.expect("model fixture");
    let workspace = TestWorkspace::new("acp-native-peer-commit");
    workspace.create();
    workspace.write_sudocode_json(&server.base_url());
    pin_agent_name(&workspace.root, AGENT);
    let mut client = spawn_stdio_client(&workspace);
    scenario_initialize(&mut client).await;
    let session = session_id_of(
        &session_new_with_meta(
            &mut client,
            &workspace.root,
            json!({"hostContext":{"version":1}}),
        )
        .await,
    );
    let root = runtime::mailbox::local_pair_root_in(&workspace.config_home);
    let sender = runtime::mailbox::Mailbox::workspace_local(&root, PEER.into());
    let inbox = runtime::mailbox::Mailbox::workspace_local(&root, AGENT.into());
    sender.ensure_conversation(AGENT).unwrap();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(sender.transcript_path(AGENT))
        .unwrap();
    let line = format!(
        "{}\n",
        json!({
            "from": PEER, "to": AGENT, "delivery": "queue",
            "body": format!("{MARKER} PARITY_SCENARIO:single_turn_text")
        })
    );
    file.write_all(line.repeat(2).as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let denied = context_request(&mut client, &session).await;
    let unread = inbox.unread_frames(PEER).unwrap();
    assert_eq!(unread.frames().len(), 2);
    let keys: Vec<_> = unread
        .frames()
        .iter()
        .map(|frame| format!("peer:{}", frame.records()[0].delivery_id()))
        .collect();
    assert_ne!(keys[0], keys[1]);
    check_peer_admission(&mut client, &session, &keys[0]).await;
    client
        .send_raw(&json!({"jsonrpc":"2.0","id":denied["id"],
        "error":{"code":-32603,"message":"context unavailable"}}))
        .await;
    input_finished(&mut client, "error").await;
    let (_, held) = client
        .send_request(
            "_sudocode/session/input",
            json!({
                "sessionId":session, "action":"snapshot"
            }),
        )
        .await;
    assert_eq!(held["result"]["state"]["paused"], true, "{held}");
    assert_eq!(held["result"]["state"]["pending"][0]["clientId"], keys[0]);
    assert_eq!(server.captured_requests().await.len(), 0);
    assert_eq!(inbox.read_position(PEER).unwrap().unwrap_or(0), 0);

    client
        .send_request_no_wait(
            "_sudocode/session/input",
            json!({
                "sessionId":session, "action":"flush"
            }),
        )
        .await;
    let retry = context_request(&mut client, &session).await;
    commit_peer_with_context(&mut client, &session, &keys[0], retry).await;
    let second = context_request(&mut client, &session).await;
    assert!(inbox.read_position(PEER).unwrap().unwrap_or(0) <= unread.frames()[0].end());
    commit_peer_with_context(&mut client, &session, &keys[1], second).await;
    let end = unread.frames()[1].end();
    timeout(RECV_TIMEOUT, async {
        while inbox.read_position(PEER).unwrap() != Some(end) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the two durable inputs retire the full prefix");
    let calls = server.captured_requests().await;
    assert_eq!(calls.len(), 2);
    for (i, call) in calls.iter().enumerate() {
        let body: Value = serde_json::from_str(&call.raw_body).unwrap();
        let messages = body["messages"].to_string();
        assert_eq!(messages.matches(MARKER).count(), i + 1);
        assert!(
            !messages.contains(&keys[0]),
            "the recalled human input never ran"
        );
    }
    client.shutdown().await;
    workspace.cleanup();
}

// Restore the pre-commit mailbox state between real process lifetimes. The
// saved session is never edited. Recreating an identical legacy frame at its
// original position lets us exercise a lost cursor write deterministically.
async fn deliver_replayed_frame(
    client: &mut AcpTestClient,
    workspace: &TestWorkspace,
    agent: &str,
) -> String {
    use std::io::Write;
    const PEER: &str = "peer-replay-source";
    let root = runtime::mailbox::local_pair_root_in(&workspace.config_home);
    let sender = runtime::mailbox::Mailbox::workspace_local(&root, PEER.into());
    let inbox = runtime::mailbox::Mailbox::workspace_local(&root, agent.into());
    sender.ensure_conversation(agent).unwrap();
    assert_eq!(inbox.read_position(PEER).unwrap().unwrap_or(0), 0);
    let line = format!(
        "{}\n",
        json!({
            "from": PEER, "to": agent, "kind": "message", "delivery": "queue",
            "body": "RESTORE-PEER-28D7 PARITY_SCENARIO:single_turn_text"
        })
    );
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(sender.transcript_path(agent))
        .unwrap();
    file.write_all(line.as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let (_, event) = client
        .recv_until(RECV_TIMEOUT, |v| {
            v["method"] == "_sudocode/session/input_update"
                && v["params"]["update"]["kind"] == "committed"
                && v["params"]["update"]["source"] == "peer"
        })
        .await
        .expect("engine must confirm this peer record");
    let id = event["params"]["update"]["clientId"]
        .as_str()
        .unwrap()
        .strip_prefix("peer:")
        .expect("peer record identity")
        .to_owned();
    assert_eq!(id.len(), 64);
    input_finished(client, "turn_complete").await;
    timeout(RECV_TIMEOUT, async {
        while inbox.read_position(PEER).unwrap() != Some(line.len() as u64) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the peer cursor must advance even on recovery");
    id
}

async fn replay_committed_peer(history: &str) {
    const AGENT: &str = "peer-replay-owner";
    let server = MockAnthropicService::spawn().await.expect("model fixture");
    let workspace = TestWorkspace::new("acp-cold-peer-receipt");
    workspace.create();
    workspace.write_sudocode_json(&server.base_url());
    pin_agent_name(&workspace.root, AGENT);
    let spawn = || {
        spawn_stdio_client_with_args_and_env(
            &workspace,
            &[],
            &[("SUDOCODE_EXPERIMENT_SHARED_SESSION_HISTORY", history)],
        )
    };
    let root = runtime::mailbox::local_pair_root_in(&workspace.config_home);
    let mut first = spawn();
    scenario_initialize(&mut first).await;
    let session = scenario_session_new(&mut first, &workspace.root).await;
    let id = deliver_replayed_frame(&mut first, &workspace, AGENT).await;
    first.shutdown().await;
    let calls = server.captured_requests().await;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].raw_body.contains("RESTORE-PEER-28D7"));
    assert!(
        !calls[0].raw_body.contains(&id),
        "private receipt reached the model"
    );
    let before = read_session_transcript(&workspace.root, &session);
    assert!(before.contains(&id));
    assert!(before.contains("peer_delivery"));

    fs::rename(&root, workspace.root.join("first-mailbox")).unwrap();
    let mut resumed = spawn();
    scenario_initialize(&mut resumed).await;
    let (_, loaded) = resumed
        .send_request(
            "session/load",
            json!({
                "sessionId": session, "cwd": workspace.root.to_string_lossy(), "mcpServers": []
            }),
        )
        .await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    assert_eq!(
        deliver_replayed_frame(&mut resumed, &workspace, AGENT).await,
        id
    );
    resumed.shutdown().await;
    let after = read_session_transcript(&workspace.root, &session);
    assert_eq!(
        after.matches("RESTORE-PEER-28D7").count(),
        before.matches("RESTORE-PEER-28D7").count(),
        "a second prompt was stored"
    );
    assert_eq!(
        server.captured_requests().await.len(),
        1,
        "replay called the model"
    );

    // Even a byte-for-byte copy of the original turn is not a receipt for
    // the new session. The fork must consume the identical frame itself.
    fs::rename(&root, workspace.root.join("resumed-mailbox")).unwrap();
    let mut branch = spawn();
    scenario_initialize(&mut branch).await;
    let fork = fork_session(
        &mut branch,
        &workspace.root,
        json!({
            "sessionId": session, "cwd": workspace.root.to_string_lossy()
        }),
    )
    .await;
    let fork_id = session_id_of(&fork);
    assert_ne!(fork_id, session);
    assert!(read_session_transcript(&workspace.root, &fork_id).contains("RESTORE-PEER-28D7"));
    assert_eq!(
        deliver_replayed_frame(&mut branch, &workspace, AGENT).await,
        id
    );
    branch.shutdown().await;
    assert_eq!(
        server.captured_requests().await.len(),
        2,
        "fork borrowed its parent's receipt"
    );
    workspace.cleanup();
}

#[tokio::test]
async fn acp_cold_peer_receipt_legacy_transcript() {
    replay_committed_peer("0").await;
}

#[tokio::test]
async fn acp_cold_peer_receipt_shared_record_log() {
    replay_committed_peer("1").await;
}

#[path = "acp_host_operations.rs"]
mod operations;
