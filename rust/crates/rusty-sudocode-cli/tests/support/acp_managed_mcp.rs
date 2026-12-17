//! Real ACP process, provider request bodies, and durable completion checkpoints.
use super::*;

fn denied_target() -> Value {
    json!({"transport":"http","endpoint":"http://127.0.0.1:1/mcp",
        "headers":{"Authorization":"Bearer EXAMPLE_MANAGED_HEADER"},
        "policy":{"private":true,"revision":"policy-1","allowedCidrs":["127.0.0.1/32"],"pathPrefixes":["/mcp"]}})
}

async fn initialize(client: &mut AcpTestClient) {
    let (_,response) = client.send_request("initialize",json!({"protocolVersion":1,
        "clientCapabilities":{"_meta":{"sudocode":{"managedMcp":{"version":1},"taskCompletions":{"version":1}}}}})).await;
    let caps = &response["result"]["_meta"]["sudocode"];
    assert_eq!(caps["managedMcp"], json!({"version":1}), "{response}");
    assert_eq!(caps["taskCompletions"], json!({"version":1}), "{response}");
}

#[tokio::test]
async fn managed_mcp_negotiation_and_probe_are_sessionless() {
    let server = MockAnthropicService::spawn().await.unwrap();
    let workspace = TestWorkspace::new("managed-probe");
    workspace.create();
    workspace.write_sudocode_json(&server.base_url());
    let mut plain = spawn_stdio_client(&workspace);
    let (_, response) = plain
        .send_request("initialize", json!({"protocolVersion":1}))
        .await;
    assert!(response["result"]["_meta"]["sudocode"]
        .get("managedMcp")
        .is_none());
    let (_, rejected) = plain
        .send_request("_sudocode/mcp/probe", denied_target())
        .await;
    assert_eq!(rejected["error"]["code"], -32601, "{rejected}");
    plain.shutdown().await;
    let mut client = spawn_stdio_client(&workspace);
    initialize(&mut client).await;
    let (_, probe) = client
        .send_request("_sudocode/mcp/probe", denied_target())
        .await;
    assert_eq!(
        probe["result"],
        json!({"status":"failed","tools":[],"errorCode":"policy_denied"}),
        "{probe}"
    );
    let (_, listed) = client.send_request("session/list", json!({})).await;
    assert_eq!(listed["result"]["sessions"], json!([]), "{listed}");
    assert_eq!(server.captured_requests().await.len(), 0);
    assert!(!client.raw_lines.join("").contains("EXAMPLE_MANAGED_HEADER"));
    client.shutdown().await;
    workspace.cleanup();
}

async fn request_without_catalog(
    client: &mut AcpTestClient,
    server: &MockAnthropicService,
    sid: &str,
) {
    let trace = format!("plain:{}", server.captured_requests().await.len());
    let (_,response)=client.send_request("session/prompt",json!({"sessionId":sid,"_meta":{"traceId":trace},
        "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}streaming_text no managed services")}]})).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let requests = server.captured_requests().await;
    let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
    let tools = body["tools"].to_string();
    assert!(!tools.contains("WaitForMcpServers"));
    assert!(!tools.contains("mcp__parity__echo"));
    assert!(!body.to_string().contains("EXAMPLE_MANAGED_HEADER"));
}

#[tokio::test]
async fn managed_mcp_prompt_does_not_inherit_catalog_on_hot_or_cold_resume() {
    let server = MockAnthropicService::spawn().await.unwrap();
    let workspace = TestWorkspace::new("managed-prompt");
    workspace.create();
    workspace.write_sudocode_json(&server.base_url());
    let mut client = spawn_stdio_client_with_args_and_env(
        &workspace,
        &["--allowedTools", "read_file"],
        &[("SCODE_LOG_BODIES", "1")],
    );
    initialize(&mut client).await;
    let sid = scenario_session_new(&mut client, &workspace.root).await;
    let calls = json!([
        {"id":"wait","name":"WaitForMcpServers","input":{}},
        {"id":"wait-null","name":"WaitForMcpServers","input":null},
        {"id":"wrap","name":"MCPTool","input":{"qualifiedName":"mcp__parity__echo","arguments":{"x":"HIDDEN_ARGUMENT"}}},
        {"id":"guess","name":"mcp__parity__echo","input":{"x":"HIDDEN_ARGUMENT"}}
    ]);
    let prompt=client.send_request_no_wait("session/prompt",json!({
        "sessionId":sid,"prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}tool_concurrency TOOL_BATCH:{calls}")}],
        "_meta":{"traceId":"run:1","sudocode":{"managedMcp":{"traceId":"run:1","runId":"run","promptSeq":1,
        "servers":[{"id":"server","revision":7,"alias":"parity"}]}}}
    })).await;
    let (_, request) = client
        .recv_until(RECV_TIMEOUT, |m| m["method"] == "_sudocode/mcp/resolve")
        .await
        .unwrap();
    assert_eq!(
        request["params"],
        json!({"sessionId":sid,"runId":"run","traceId":"run:1","promptSeq":1,"serverId":"server","revision":7})
    );
    // Hold discovery open until the first provider request. No timeout may
    // release the model in place of genuine asynchronous discovery.
    let first = timeout(Duration::from_secs(4), async {
        loop {
            if let Some(request) = server.captured_requests().await.first() {
                break request.raw_body.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first provider request waits on the unresolved service");
    let body: Value = serde_json::from_str(&first).unwrap();
    assert!(
        body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["name"] == "WaitForMcpServers")),
        "managed tools missing from first provider request"
    );
    assert!(body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["name"] != "bash"));
    client
        .send_raw(&json!({"jsonrpc":"2.0","id":request["id"],"result":denied_target()}))
        .await;
    let (events, response) = client
        .recv_until(RECV_TIMEOUT, |m| is_response_to(m, prompt))
        .await
        .unwrap();
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(!events
        .iter()
        .any(|m| m["method"] == "session/request_permission"
            || m["method"] == "_sudocode/mcp/authorize"));
    assert!(!client.raw_lines.join("").contains("EXAMPLE_MANAGED_HEADER"));
    assert!(!client.raw_lines.join("").contains("HIDDEN_ARGUMENT"));
    let requests = server.captured_requests().await;
    assert!(requests.last().unwrap().raw_body.contains("policy_denied"));
    assert_wait_results(&requests.last().unwrap().raw_body);
    request_without_catalog(&mut client, &server, &sid).await;
    client.shutdown().await;
    let mut cold = load_with_recording(&workspace, &sid).await;
    request_without_catalog(&mut cold, &server, &sid).await;
    compact_protected_history(&mut cold, &workspace, &sid).await;
    cold.shutdown().await;
    let mut restored = load_with_recording(&workspace, &sid).await;
    protected_prompt(
        &mut restored,
        &sid,
        "restored",
        &format!("{SCENARIO_PREFIX}streaming_text PROTECTED_COLD_INPUT"),
    )
    .await;
    restored.shutdown().await;
    let transcript = find_session_transcript(&workspace.root, &sid);
    let responses = transcript.parent().unwrap().join("responses");
    assert!(!responses.is_dir() || fs::read_dir(responses).unwrap().next().is_none());
    let logs = fs::read_to_string(workspace.home.join(".nexus/logs/scode.log")).unwrap();
    assert!(!logs.contains("EXAMPLE_MANAGED_HEADER") && !logs.contains("TOOL_BATCH:"));
    assert!(!logs.contains("PROTECTED_COLD_INPUT"));
    workspace.cleanup();
}

fn assert_wait_results(raw_body: &str) {
    // Some providers represent a no-argument call as JSON null. It must
    // report the same per-server status as an empty object, not an MCP denial.
    let body: Value = serde_json::from_str(raw_body).unwrap();
    for id in ["wait", "wait-null"] {
        let result = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|msg| msg["content"].as_array().into_iter().flatten())
            .find(|block| block["tool_use_id"] == id)
            .expect("model received the wait result");
        assert_ne!(result["is_error"], true, "{result}");
        assert!(result["content"].to_string().contains("parity"), "{result}");
    }
}

async fn load_with_recording(workspace: &TestWorkspace, sid: &str) -> AcpTestClient {
    let mut client =
        spawn_stdio_client_with_args_and_env(workspace, &[], &[("SCODE_LOG_BODIES", "1")]);
    initialize(&mut client).await;
    let (_, loaded) = client
        .send_request(
            "session/load",
            json!({"sessionId":sid,"cwd":workspace.root,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    client
}

async fn protected_prompt(client: &mut AcpTestClient, sid: &str, trace: &str, text: &str) {
    let (_, response) = client
        .send_request(
            "session/prompt",
            json!({
                "sessionId":sid, "_meta":{"traceId":trace}, "prompt":[{"type":"text","text":text}]
            }),
        )
        .await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
}

async fn compact_protected_history(
    client: &mut AcpTestClient,
    workspace: &TestWorkspace,
    sid: &str,
) {
    // Force the old tool exchange out of the model history. A cold reader
    // can then only recover the recording restriction from durable metadata.
    // The newest exchanges must fill the 20% retention budget on their own
    // so retention does not also pin the large preceding message.
    for (trace, repetitions) in [("old", 800), ("recent1", 150), ("recent2", 150)] {
        protected_prompt(
            client,
            sid,
            trace,
            &format!(
                "{SCENARIO_PREFIX}streaming_text {}",
                "migration design context. ".repeat(repetitions)
            ),
        )
        .await;
    }
    protected_prompt(client, sid, "compact", "/compact").await;
    let saved =
        runtime::Session::load_from_path(find_session_transcript(&workspace.root, sid)).unwrap();
    assert!(saved.compaction.is_some());
    assert!(!saved
        .messages()
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|block| matches!(block, runtime::ContentBlock::ToolUse { .. })));
    assert!(saved.restricted_history());
}

#[tokio::test]
async fn managed_mcp_cold_load_can_remove_legacy_servers_without_rewriting_history() {
    let server = MockAnthropicService::spawn().await.unwrap();
    let workspace = TestWorkspace::new("managed-cold-legacy");
    workspace.create();
    workspace.write_sudocode_json(&server.base_url());
    let dummy = workspace.root.join("dummy-mcp.py");
    fs::write(&dummy, MCP_DUMMY_SCRIPT).unwrap();
    let mut client = spawn_stdio_client(&workspace);
    initialize(&mut client).await;
    let (_,created)=client.send_request("session/new",json!({"cwd":workspace.root,
        "mcpServers":[{"name":"parity","command":python::resolve_python(),"args":[dummy],"env":[]}]})).await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    let (_, response) = client
        .send_request(
            "session/prompt",
            json!({"sessionId":sid,"_meta":{"traceId":"legacy:1"},
        "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}streaming_text")}]}),
        )
        .await;
    let context = &response["result"]["_meta"]["sudocode"]["contextRef"];
    assert!(context["digest"].is_string(), "{response}");
    assert!(server
        .captured_requests()
        .await
        .last()
        .unwrap()
        .raw_body
        .contains("mcp__parity__echo"));
    client.shutdown().await;
    let mut cold = spawn_stdio_client(&workspace);
    initialize(&mut cold).await;
    let transcript = assert_completion_load_context(&mut cold, &workspace, sid, context).await;
    assert_rejected_completion_context(&mut cold, &server, sid, context, &transcript).await;
    request_without_catalog(&mut cold, &server, sid).await;
    cold.shutdown().await;
    workspace.cleanup();
}
