//! Real process checks for the session-scoped host services.
use super::*;

const MEMORY: &str = "_sudocode/session/memory";

async fn memory(client: &mut AcpTestClient, sid: &str, op: Value) -> Value {
    let (_, reply) = client
        .send_request(MEMORY, json!({"sessionId": sid, "operation": op}))
        .await;
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"]["result"].clone()
}

#[tokio::test]
async fn memory_is_scoped_negotiated_and_revision_checked_without_model_traffic() {
    let server = MockAnthropicService::spawn().await.unwrap();
    let ws = TestWorkspace::new("memory-management");
    ws.create();
    ws.write_sudocode_json(&server.base_url());
    let root = ws.root.join("memory");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("topic.md");
    fs::write(&path, "one").unwrap();
    let mut client = spawn_stdio_client_with_args_and_env(
        &ws,
        &[],
        &[("SUDOCODE_MEMORY_DIR", root.to_str().unwrap())],
    );
    let (_, init) = client
        .send_request(
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": {"_meta": {"sudocode": {
                    "memoryManagement":{"version":1}, "vaultApproval":{"version":1},
                    "tasks":{"version":1}, "sessionCron":{"version":1}
                }}}
            }),
        )
        .await;
    let caps = &init["result"]["_meta"]["sudocode"];
    for feature in ["memoryManagement", "tasks", "sessionCron"] {
        assert_eq!(caps[feature]["version"], 1, "{feature}");
    }
    assert!(caps.get("vaultApproval").is_none());
    let (_, global) = client.send_request("_sudocode/cron/list", json!({})).await;
    assert!(global["error"].is_object(), "{global}");
    let sid = session_id_of(&session_new_with_meta(&mut client, &ws.root, json!({})).await);
    let read = json!({"op":"read","id":"topic.md"});
    let before = memory(&mut client, &sid, read.clone()).await;
    assert_eq!(before["content"], "one", "{before}");
    let replace =
        json!({"op":"replace","id":"topic.md","content":"two","revision":before["revision"]});
    assert_eq!(
        memory(&mut client, &sid, replace.clone()).await["kind"],
        "unavailable"
    );
    set_permission_mode(&mut client, &sid, "workspace-write").await;
    for name in [
        "../topic.md",
        "/topic.md",
        "..\\topic.md",
        "foo:stream.md",
        ".hidden.md",
        "note.txt",
    ] {
        assert_eq!(
            memory(&mut client, &sid, json!({"op":"read","id":name})).await["kind"],
            "unavailable"
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&path, root.join("link.md")).unwrap();
        assert_eq!(
            memory(&mut client, &sid, json!({"op":"read","id":"link.md"})).await["kind"],
            "unavailable"
        );
    }
    let changed = memory(&mut client, &sid, replace.clone()).await;
    assert_eq!(changed["content"], "two", "{changed}");
    assert_ne!(before["revision"], changed["revision"]);
    assert_eq!(memory(&mut client, &sid, replace).await["kind"], "conflict");
    let delete = |rev: &Value| json!({"op":"delete","id":"topic.md","revision":rev});
    assert_eq!(
        memory(&mut client, &sid, delete(&before["revision"])).await["kind"],
        "conflict"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "two");
    let disabled = session_id_of(
        &session_new_with_meta(&mut client, &ws.root, json!({"memory":"disabled"})).await,
    );
    assert_eq!(
        memory(&mut client, &disabled, read.clone()).await["kind"],
        "unavailable"
    );
    assert_eq!(
        memory(&mut client, &sid, delete(&changed["revision"])).await["kind"],
        "deleted"
    );
    assert_eq!(memory(&mut client, &sid, read).await["kind"], "missing");
    assert!(!path.exists());
    client.shutdown().await;
    let mut client = spawn_stdio_client(&ws);
    scenario_initialize(&mut client).await;
    let sid = scenario_session_new(&mut client, &ws.root).await;
    let (_, denied) = client
        .send_request(MEMORY, json!({"sessionId":sid, "operation":{"op":"list"}}))
        .await;
    assert!(denied.get("error").is_some());
    assert!(
        server.captured_requests().await.is_empty(),
        "memory management invoked the model"
    );
    client.shutdown().await;
    ws.cleanup();
}

async fn start_tool(
    client: &mut AcpTestClient,
    sid: &str,
    id: &str,
    tool: &str,
    input: Value,
) -> u64 {
    let calls = json!([{"id":id,"name":tool,"input":input}]);
    let prompt = client.send_request_no_wait("session/prompt",json!({
        "sessionId":sid, "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}tool_concurrency TOOL_BATCH:{calls}")}]
    })).await;
    let context = context_request(client, sid).await;
    answer_context(client, context, "Current skills: host:check@1").await;
    prompt
}

async fn finish_tool(client: &mut AcpTestClient, prompt: u64) {
    let (_, completed) = client
        .recv_until(RECV_TIMEOUT, |v| is_response_to(v, prompt))
        .await
        .unwrap();
    assert_eq!(completed["result"]["stopReason"], "end_turn", "{completed}");
}

#[tokio::test]
async fn skill_contents_are_requested_per_use_and_revocation_has_no_local_fallback() {
    let server = MockAnthropicService::spawn().await.unwrap();
    let ws = TestWorkspace::new("skill-revocation");
    ws.create();
    ws.write_sudocode_json(&server.base_url());
    let mut client = spawn_stdio_client(&ws);
    let (_, init) = client
        .send_request("initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(
        init["result"]["_meta"]["sudocode"]["hostSkills"]["version"],
        1
    );
    let sid = session_id_of(
        &session_new_with_meta(&mut client, &ws.root, json!({"hostContext":{"version":1}})).await,
    );
    set_permission_mode(&mut client, &sid, "allow").await;
    for (index, approved) in [true, false].into_iter().enumerate() {
        let prompt = start_tool(
            &mut client,
            &sid,
            &format!("skill-{index}"),
            "Skill",
            json!({"skill":"host:check@1"}),
        )
        .await;
        let (_, req) = client
            .recv_until(RECV_TIMEOUT, |v| {
                is_server_request(v, "_sudocode/session/skill") || is_response_to(v, prompt)
            })
            .await
            .unwrap();
        assert_eq!(
            req["params"],
            json!({"sessionId":sid,"name":"check@1"}),
            "{req}"
        );
        let mut reply = json!({"jsonrpc":"2.0","id":req["id"]});
        if approved {
            reply["result"] = json!({"content":"INSTRUCTIONS_FROM_HOST"});
        } else {
            reply["error"] = json!({"code":-32603,"message":"PRIVATE_WITHDRAWAL_REASON"});
        }
        client.send_raw(&reply).await;
        finish_tool(&mut client, prompt).await;
        let requests = server.captured_requests().await;
        let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
        let last = body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        assert_eq!(last.contains("INSTRUCTIONS_FROM_HOST"), approved, "{last}");
        assert!(!last.contains("PRIVATE_WITHDRAWAL_REASON"));
        assert!(!body["system"]
            .to_string()
            .contains("INSTRUCTIONS_FROM_HOST"));
    }
    client.shutdown().await;
    ws.cleanup();
}

#[cfg(unix)]
async fn answer_review(client: &mut AcpTestClient, sid: &str, choice: &str, version: u64) {
    let (_, question) = client
        .recv_until(RECV_TIMEOUT, |v| {
            is_server_request(v, "session/request_permission")
        })
        .await
        .unwrap();
    let request = &question["params"];
    assert_eq!(request["sessionId"], sid);
    assert_eq!(
        request["toolCall"]["_meta"]["sudocode"]["vaultApproval"]["challenge"],
        "PRIVATE_PREVIEW"
    );
    let options = request["options"].as_array().unwrap();
    assert_eq!(options.len(), 2);
    assert_eq!(options[0]["kind"], "allow_once");
    assert_eq!(options[1]["kind"], "reject_once");
    client
        .send_raw(&json!({"jsonrpc":"2.0","id":question["id"],"result":{
            "outcome":{"outcome":"selected","optionId":choice},
            "_meta":{"sudocode":{"vaultApproval":{"version":version,"receipt":"PRIVATE_RECEIPT"}}}
        }}))
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn vault_requires_a_one_time_receipt_and_never_returns_proofs_to_the_model() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let server = MockAnthropicService::spawn().await.unwrap();
    let ws = TestWorkspace::new("vault-approval");
    ws.create();
    ws.write_sudocode_json(&server.base_url());
    // Darwin limits Unix socket paths to 103 bytes.
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let path = sockets.path().join("executor");
    let listener = UnixListener::bind(&path).unwrap();
    let mut client = spawn_stdio_client_with_args_and_env(
        &ws,
        &[],
        &[("SCODE_VAULT_SOCKET", path.to_str().unwrap())],
    );
    let (_, init) = client.send_request("initialize", json!({
        "protocolVersion":1,"clientCapabilities":{"_meta":{"sudocode":{"vaultApproval":{"version":1}}}}
    })).await;
    assert_eq!(
        init["result"]["_meta"]["sudocode"]["vaultApproval"]["version"],
        1
    );
    let sid = session_id_of(
        &session_new_with_meta(&mut client, &ws.root, json!({"hostContext":{"version":1}})).await,
    );
    set_permission_mode(&mut client, &sid, "workspace-write").await;
    for (index, (choice, version)) in [
        ("reject_once", 1),
        ("allow_always", 1),
        ("allow_once", 2),
        ("allow_once", 1),
    ]
    .into_iter()
    .enumerate()
    {
        let prompt = start_tool(
            &mut client,
            &sid,
            &format!("use-{index}"),
            "vault_use",
            json!({"operation":"inspect"}),
        )
        .await;
        let (socket, _) = timeout(RECV_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut io = BufReader::new(socket);
        let mut line = String::new();
        timeout(RECV_TIMEOUT, io.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"session":sid,"method":"vault_use","input":{"operation":"inspect"}})
        );
        io.get_mut()
            .write_all(b"{\"challenge\":\"PRIVATE_PREVIEW\"}\n")
            .await
            .unwrap();
        answer_review(&mut client, &sid, choice, version).await;
        line.clear();
        timeout(RECV_TIMEOUT, io.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let authorized = choice == "allow_once" && version == 1;
        if authorized {
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"approval":"PRIVATE_RECEIPT"})
            );
            io.get_mut()
                .write_all(b"{\"result\":\"PUBLIC_RESULT\"}\n")
                .await
                .unwrap();
        } else {
            assert!(
                line.is_empty(),
                "denied socket must close without a receipt"
            );
        }
        finish_tool(&mut client, prompt).await;
        let requests = server.captured_requests().await;
        let body = &requests.last().unwrap().raw_body;
        assert_eq!(body.contains("PUBLIC_RESULT"), authorized);
        assert!(!body.contains("PRIVATE_PREVIEW"));
        assert!(!body.contains("PRIVATE_RECEIPT"));
    }
    client.shutdown().await;
    ws.cleanup();
}
