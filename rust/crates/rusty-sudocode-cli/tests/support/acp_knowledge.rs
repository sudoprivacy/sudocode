//! Real stdio ACP, a pinned local MCP endpoint and the provider's captured requests.
use super::*;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, UdpSocket};
use tokio::io::AsyncReadExt;

fn golden() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../spec/knowledge_evidence_v1.json"
    ))
    .unwrap()
}

async fn negotiated(client: &mut AcpTestClient) {
    let caps = json!({"managedMcp":{"version":1},"knowledgeContext":{"version":1},"managedMcpEvidence":{"version":1}});
    let (_, response) = client
        .send_request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sudocode":caps}}}),
        )
        .await;
    for (key, value) in caps.as_object().unwrap() {
        assert_eq!(response["result"]["_meta"]["sudocode"][key], *value);
    }
}

#[tokio::test]
async fn private_context_is_opt_in_and_never_becomes_history() {
    let provider = MockAnthropicService::spawn().await.unwrap();
    let workspace = TestWorkspace::new("knowledge-context");
    workspace.create();
    workspace.write_sudocode_json(&provider.base_url());
    for enabled in [false, true] {
        let mut client =
            spawn_stdio_client_with_args_and_env(&workspace, &[], &[("SCODE_LOG_BODIES", "1")]);
        if enabled {
            negotiated(&mut client).await;
        } else {
            let (_, init) = client
                .send_request("initialize", json!({"protocolVersion":1}))
                .await;
            assert!(init["result"]["_meta"]["sudocode"]
                .get("knowledgeContext")
                .is_none());
        }
        let sid = scenario_session_new(&mut client, &workspace.root).await;
        let turns = if enabled { 20 } else { 1 };
        for n in 1..=turns {
            let rule = format!("VERIFY_SITE_ONLY_{n:02}");
            let context = json!({"runId":"r","promptSeq":n,"traceId":"t","mode":"legacy","state":"blocked","rules":rule});
            let (_,answer)=client.send_request("session/prompt",json!({"sessionId":sid,
                "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}streaming_text literal [[K1]]")}],
                "_meta":{"traceId":"t","sudocode":{"knowledgeContext":context}}})).await;
            assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
            assert!(answer["result"]["_meta"]["sudocode"]
                .get("managedMcpEvidence")
                .is_none());
            let requests = provider.captured_requests().await;
            let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
            assert_eq!(body["system"].to_string().contains(&rule), enabled);
            assert_eq!(
                body.to_string().matches("VERIFY_SITE_ONLY_").count(),
                usize::from(enabled)
            );
            assert!(!body["messages"].to_string().contains("VERIFY_SITE_ONLY_"));
            assert!(body["messages"].to_string().contains("[[K1]]"));
        }
        client.shutdown().await;
        let history = fs::read_to_string(find_session_transcript(&workspace.root, &sid)).unwrap();
        assert!(!history.contains("VERIFY_SITE_ONLY_"));
        assert!(!fs::read_to_string(workspace.log_path())
            .unwrap()
            .contains("VERIFY_SITE_ONLY_"));
    }
    workspace.cleanup();
}

async fn mcp_listener() -> (Value, tokio::task::JoinHandle<()>) {
    // The production guard refuses loopback. Obtain the private local interface
    // through a route lookup only (no UDP datagrams), bind an ephemeral port
    // and reject every non-local peer. No requests leave the machine.
    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    probe.connect("192.0.2.1:9").unwrap();
    let ip = probe.local_addr().unwrap().ip();
    assert!(matches!(ip,IpAddr::V4(v4) if v4.is_private()));
    let listener = TcpListener::bind((ip, 0)).await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let (socket, peer) = listener.accept().await.unwrap();
            if peer.ip() != ip {
                continue;
            }
            let mut reader = BufReader::new(socket);
            let mut bytes = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(len) = line.to_lowercase().strip_prefix("content-length:") {
                    bytes = len.trim().parse().unwrap();
                }
            }
            let mut buf = vec![0; bytes];
            reader.read_exact(&mut buf).await.unwrap();
            let req: Value = serde_json::from_slice(&buf).unwrap();
            let result = match req["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"local","version":"1"}})
                }
                "notifications/initialized" => json!({}),
                "tools/list" => {
                    json!({"tools":(["search_knowledge","read_document"]).map(|name|json!({"name":name,"description":"read","inputSchema":{"type":"object","properties":{}}}))})
                }
                "tools/call" => {
                    let mut data = golden()["structuredContent"].clone();
                    data["evidence_key"] = json!("FAKE_UPSTREAM_KEY");
                    data["results"][0]["evidence_key"] = json!("FAKE_UPSTREAM_KEY");
                    if req["params"]["name"] == "read_document" {
                        let mut rows = data["results"].clone();
                        rows.as_array_mut().unwrap().extend(
                            golden()["adjacent"]["rows"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .cloned(),
                        );
                        for row in rows.as_array_mut().unwrap() {
                            row["knowledge_base"] = row["knowledge_base_id"].clone();
                        }
                        rows[1]["faq_question"] = rows[1]["faq_standard_question"].clone();
                        data = json!({"knowledge_base_id":rows[0]["knowledge_base"],"knowledge_id":rows[0]["knowledge_id"],"chunks":rows,
                            "offset":10,"next_offset":14,"total_chunks":20,"fetched_chunks":4});
                    }
                    json!({"content":[{"type":"text","text":"Never use this unstructured copy."}],"structuredContent":data})
                }
                other => panic!("unexpected method: {other}"),
            };
            let body = json!({"jsonrpc":"2.0","id":req["id"],"result":result}).to_string();
            let http=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            reader.get_mut().write_all(http.as_bytes()).await.unwrap();
        }
    });
    (
        json!({"transport":"http","endpoint":endpoint,"headers":{"Authorization":"Bearer HIDDEN_SECRET"},
        "policy":{"revision":"r1","private":true,"allowedCidrs":[format!("{ip}/32")],"pathPrefixes":["/mcp"]}}),
        task,
    )
}

fn check_segments(events: &[Value], terminal: &Value) {
    let mut segments = Vec::<(Value, String)>::new();
    for msg in events {
        let update = &msg["params"]["update"];
        if update["sessionUpdate"] != "agent_message_chunk" {
            continue;
        }
        let origin = &update["_meta"]["sudocode"]["managedMcpEvidence"];
        assert!(
            origin["requestSeq"].is_u64() && origin["segmentId"].is_string(),
            "{update}"
        );
        if segments.last().is_none_or(|(id, _)| id != origin) {
            segments.push((origin.clone(), String::new()));
        }
        segments
            .last_mut()
            .unwrap()
            .1
            .push_str(update["content"]["text"].as_str().unwrap());
    }
    assert_eq!(terminal["version"], 1);
    let expected: Vec<_> = segments
        .iter()
        .map(|(origin, text)| {
            let mut result = origin.clone();
            result["contentDigest"] = json!(format!("{:x}", Sha256::digest(text.as_bytes())));
            result["lengthUtf16"] = json!(text.encode_utf16().count());
            result
        })
        .collect();
    assert_eq!(terminal["segments"], json!(expected));
    assert_eq!(segments.first().unwrap().0["requestSeq"], 1);
    assert!(segments.last().unwrap().0["requestSeq"].as_u64().unwrap() >= 3);
}

// A real managed endpoint requires an RFC1918 adapter. The regular suite also
// runs the negotiation/history test on isolated, loopback-only CI hosts.
#[tokio::test]
#[ignore = "requires a private IPv4 interface for the local managed MCP fixture"]
async fn authenticated_evidence_and_read_cursor() {
    for sequential in [false, true] {
        check_live_evidence(sequential).await;
    }
    check_projection_budget().await;
}

// Reuse the real MCP transport and exercise byte-exact limits at the public
// projection boundary, independent of model discovery and tokenizer estimates.
async fn check_projection_budget() {
    use runtime::managed_tools::{Binding, Host, KnowledgeContext, Operation, Reply, Turn};
    struct LocalHost(Value);
    #[async_trait::async_trait]
    impl Host for LocalHost {
        async fn request(&self, op: Operation, params: Value) -> Option<Reply> {
            Some(Reply(match op {
                Operation::Resolve => self.0.clone(),
                Operation::Authorize => json!({"allowed":true}),
                Operation::Evidence if params["phase"] == "prepare" => {
                    golden()["prepareAck"].clone()
                }
                Operation::Evidence => golden()["exposeAck"].clone(),
            }))
        }
    }
    let (config, task) = mcp_listener().await;
    let binding = Binding::parse(
        json!({"runId":"r","promptSeq":1,"traceId":"t",
        "servers":[{"id":"site:knowledge","alias":"kb","revision":6}]}),
        Some("t"),
    )
    .unwrap();
    let context = KnowledgeContext::parse(
        json!({"runId":"r","promptSeq":1,"traceId":"t",
        "mode":"knowledge_v1","state":"mounted","alias":"kb","rules":"SITE_RULE"}),
        Some("t"),
        Some(&binding),
        true,
    )
    .unwrap();
    let turn = Turn::start(
        Some(binding),
        Some(context),
        std::sync::Arc::new(LocalHost(config)),
    );
    let tools = turn.definitions(65536, 8, true, |_| true);
    if tools.iter().any(|t| t["name"] == "WaitForMcpServers") {
        turn.execute("WaitForMcpServers", "wait", json!({}), None)
            .await
            .unwrap();
        turn.definitions(65536, 8, true, |_| true);
    }
    let marker = turn
        .execute("mcp__kb__search_knowledge", "call", json!({}), None)
        .await
        .unwrap();
    let mut full = marker.clone();
    let note = turn
        .project_knowledge(&[], &mut [("call", &mut full)], 4096)
        .await;
    assert!(full.contains("普通采购达到"));
    let mut tight = marker.clone();
    let budget = note.len() + 10;
    let hint = turn
        .project_knowledge(&[], &mut [("call", &mut tight)], budget)
        .await;
    assert!(hint.len() + tight.len() <= budget + marker.len(), "{tight}");
    assert!(!turn.request_bound() && tight.contains("incomplete"));
    let mut exact = marker.clone();
    let budget = note.len() + full.len() - marker.len();
    turn.project_knowledge(&[], &mut [("call", &mut exact)], budget)
        .await;
    assert_eq!(exact, full);
    task.abort();
}

async fn check_live_evidence(sequential: bool) {
    let provider = MockAnthropicService::spawn().await.unwrap();
    let workspace = TestWorkspace::new("knowledge");
    workspace.create();
    workspace.write_sudocode_json(&provider.base_url());
    let (config, task) = mcp_listener().await;
    let mut client = spawn_stdio_client(&workspace);
    negotiated(&mut client).await;
    let sid = scenario_session_new(&mut client, &workspace.root).await;
    let path = workspace.root.join("calls.json");
    exchange_evidence(&mut client, &sid, &path, &config, sequential).await;
    check_model(&provider, sequential).await;
    if !sequential {
        check_carried(&mut client, &provider, &sid, &config).await;
    }
    assert!(!client.raw_lines.join("").contains("普通采购达到"));
    assert!(!client.raw_lines.join("").contains("HIDDEN_SECRET"));
    client.shutdown().await;
    task.abort();
    let history = fs::read_to_string(find_session_transcript(&workspace.root, &sid)).unwrap();
    assert!(!history.contains("SITE_STYLE") && !history.contains("普通采购达到"));
    assert!(!history.contains("[[K7]]") && !history.contains("[[K6]]"));
    if !sequential {
        assert!(history.contains("😀A〔引用〕〔引用〕 B〔引用〕 ?〔引用〕"));
        assert!(history.contains("literal [[K5]]"));
        assert!(!history.contains("😀A[1]"));
    }
    workspace.cleanup();
}

async fn exchange_evidence(
    client: &mut AcpTestClient,
    sid: &str,
    path: &Path,
    config: &Value,
    sequential: bool,
) {
    let fixture = golden();
    let prompt = send_lookup(client, sid, path).await;
    let mut resolve = None;
    let mut started = false;
    let mut connection = Value::Null;
    let mut events = Vec::new();
    let mut exposes = 0;
    let answer = loop {
        let msg = client.recv().await;
        if is_response_to(&msg, prompt) {
            break msg;
        }
        events.push(msg.clone());
        let params = &msg["params"];
        let result = match msg["method"].as_str().unwrap_or_default() {
            "_sudocode/mcp/resolve" => {
                resolve = Some(msg["id"].clone());
                None
            }
            "_sudocode/mcp/authorize" => {
                connection = params["connectionId"].clone();
                Some(json!({"allowed":true}))
            }
            "_sudocode/mcp/evidence" if params["phase"] == "prepare" => {
                assert!(connection.is_string());
                assert_eq!(params["connectionId"], connection);
                assert_eq!(params["sessionId"], sid);
                Some(check_prepare(
                    params,
                    &fixture,
                    &connection,
                    sid,
                    sequential,
                ))
            }
            "_sudocode/mcp/evidence" => {
                exposes += 1;
                if !sequential && exposes == 1 {
                    // A third request sees the actual retrieved material. Its
                    // preface must be safe even in the pre-tool checkpoint.
                    fs::write(path,json!([{"name":"WaitForMcpServers","id":"last","input":{},"stream_prelude":"😀A[[K7]][[K7]] B[[K6]] ?[[K99]]"}]).to_string()).unwrap();
                }
                Some(check_expose(
                    params,
                    &fixture,
                    &connection,
                    sid,
                    sequential,
                    exposes,
                ))
            }
            "session/update" => {
                if params["update"]["sessionUpdate"] == "agent_message_chunk" {
                    started = true;
                }
                None
            }
            _ => None,
        };
        if let Some(result) = result {
            client
                .send_raw(&json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
                .await;
        }
        if started {
            if let Some(id) = resolve.take() {
                let name = if sequential {
                    "mcp__kb__read_document"
                } else {
                    "mcp__kb__search_knowledge"
                };
                fs::write(path,json!([{"name":name,"id":"call-example","input":{"query_test":"DO_NOT_RECEIPT"}}]).to_string()).unwrap();
                client
                    .send_raw(&json!({"jsonrpc":"2.0","id":id,"result":config}))
                    .await;
            }
        }
    };
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(exposes, 2, "{events:#?}");
    check_segments(
        &events,
        &answer["result"]["_meta"]["sudocode"]["managedMcpEvidence"],
    );
}

fn check_prepare(
    params: &Value,
    fixture: &Value,
    connection: &Value,
    sid: &str,
    sequential: bool,
) -> Value {
    let mut expected = fixture["prepare"].clone();
    expected["connectionId"] = connection.clone();
    expected["sessionId"] = json!(sid);
    if sequential {
        expected["toolName"] = json!("read_document");
        expected["coverage"]["readMode"] = json!("sequential");
        expected["coverage"]["offset"] = json!(10);
        expected["coverage"]["totalChunks"] = json!(20);
        expected["coverage"]["fetchedChunks"] = json!(4);
        expected["items"].as_array_mut().unwrap().extend(
            fixture["adjacent"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
        expected["coverage"]["upstreamNextOffset"] = json!(14);
    }
    assert_eq!(*params, expected);
    let mut ack = fixture["prepareAck"].clone();
    if sequential {
        ack["items"].as_array_mut().unwrap().extend(
            fixture["adjacent"]["ack"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
    }
    ack
}
fn check_expose(
    params: &Value,
    fixture: &Value,
    connection: &Value,
    sid: &str,
    sequential: bool,
    exposes: usize,
) -> Value {
    let mut expected = fixture["expose"].clone();
    expected["connectionId"] = connection.clone();
    expected["sessionId"] = json!(sid);
    if !sequential && exposes == 2 {
        expected["requestSeq"] = json!(4);
    }
    if sequential {
        expected["receipts"][0]["visiblePrefix"] = json!(4);
        expected["receipts"][0]["ordinals"] = json!([0, 1, 2, 3]);
        if exposes == 2 {
            expected["requestSeq"] = json!(4);
            expected["receipts"][0]["visiblePrefix"] = json!(1);
            expected["receipts"][0]["ordinals"] = json!([0]);
        }
    }
    assert_eq!(*params, expected);
    if sequential {
        json!({"allowedKeys":["K6","K7"]})
    } else {
        fixture["exposeAck"].clone()
    }
}

async fn check_model(provider: &MockAnthropicService, sequential: bool) {
    let requests = provider.captured_requests().await;
    assert_eq!(requests.len(), if sequential { 3 } else { 4 });
    let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
    assert!(body["system"].to_string().contains("SITE_STYLE"));
    let result = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .find(|b| b["tool_use_id"] == "call-example")
        .unwrap();
    let model: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(model["results"][0]["evidence"][1]["evidence_key"], "K7");
    assert_eq!(
        model["results"][0]["evidence"][1]["text"],
        "紧急采购仍需按规定履行事后备案。"
    );
    if sequential {
        assert_eq!(model["next_offset"], 11);
        assert!(!model.to_string().contains("申请方式"));
    } else {
        assert_eq!(model["results"][1]["evidence"][0]["text"], "线下👩‍⚕️\n申请。");
    }
    assert!(!model.to_string().contains("FAKE_UPSTREAM_KEY"));
}

async fn check_carried(
    client: &mut AcpTestClient,
    provider: &MockAnthropicService,
    sid: &str,
    config: &Value,
) {
    let text = "😀A〔引用〕〔引用〕 B〔引用〕 ?〔引用〕";
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let anchors = |positions: &[usize]| {
        positions
            .iter()
            .map(|n| json!({"digest":digest,"position":n}))
            .collect::<Vec<_>>()
    };
    // The old allocation was K7 before K6. The host numbers the sources
    // by occurrence, rechecks them and issues a fresh, unrelated allocation.
    for approve in [true, false] {
        let carried = json!([{"key":"K1","number":1,"anchors":anchors(&[3,7])},{"key":"K2","number":2,"anchors":anchors(&[13])}]);
        let context = json!({"runId":"followup","promptSeq":1,"traceId":"trace-followup","mode":"knowledge_v1","state":"mounted","alias":"kb","rules":"SITE_RULE","carried":carried});
        let binding = json!({"runId":"followup","promptSeq":1,"traceId":"trace-followup","servers":[{"id":"site:knowledge","alias":"kb","revision":6}]});
        let prompt=client.send_request_no_wait("session/prompt",json!({"sessionId":sid,
          "prompt":[{"type":"text","text":format!("{SCENARIO_PREFIX}streaming_text literal [[K5]]")}],
          "_meta":{"traceId":"trace-followup","sudocode":{"managedMcp":binding,"knowledgeContext":context}}})).await;
        let mut saw_expose = false;
        loop {
            let msg = client.recv().await;
            if is_response_to(&msg, prompt) {
                assert_eq!(msg["result"]["stopReason"], "end_turn", "{msg}");
                break;
            }
            let result = match msg["method"].as_str().unwrap_or_default() {
                "_sudocode/mcp/resolve" => config.clone(),
                "_sudocode/mcp/evidence" => {
                    let params = &msg["params"];
                    assert_eq!(params["phase"], "expose");
                    assert_eq!(params["receipts"], json!([]));
                    if !saw_expose {
                        assert_eq!(params["carriedKeys"], json!(["K1", "K2"]));
                    }
                    saw_expose = true;
                    if approve {
                        json!({"allowedKeys":["K1","K2"]})
                    } else {
                        json!({"allowedKeys":[]})
                    }
                }
                _ => continue,
            };
            client
                .send_raw(&json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
                .await;
        }
        assert!(saw_expose);
        let requests = provider.captured_requests().await;
        let body: Value = serde_json::from_str(&requests.last().unwrap().raw_body).unwrap();
        let messages = body["messages"].to_string();
        assert!(messages.contains("literal [[K5]]"));
        assert!(!messages.contains("[[K7]]") && !messages.contains("[[K6]]"));
        assert_eq!(
            messages.contains("😀A[1] B[2] ?〔引用〕"),
            approve,
            "{messages}"
        );
        assert_eq!(messages.contains(text), !approve);
        assert_eq!(
            body["system"]
                .to_string()
                .contains("Approved prior citations"),
            approve
        );
        assert!(!body.to_string().contains(&digest));
    }
}

async fn send_lookup(client: &mut AcpTestClient, sid: &str, path: &Path) -> u64 {
    fs::write(path,json!([{"name":"WaitForMcpServers","id":"wait","input":{},"stream_prelude":"Early [[K7]]"}]).to_string()).unwrap();
    let text = format!(
        "{SCENARIO_PREFIX}tool_concurrency TOOL_BATCH_FILE:{}",
        json!(path)
    );
    let context = json!({"runId":"run-example","promptSeq":2,"traceId":"trace-example","mode":"knowledge_v1","state":"mounted",
        "alias":"kb","rules":"SITE_RULE","topics":["PURCHASING"],"guidance":"SITE_STYLE"});
    let binding = json!({"runId":"run-example","promptSeq":2,"traceId":"trace-example","servers":[{"id":"site:knowledge","alias":"kb","revision":6}]});
    client.send_request_no_wait("session/prompt",json!({"sessionId":sid,"prompt":[{"type":"text","text":text}],
        "_meta":{"traceId":"trace-example","sudocode":{"managedMcp":binding,"knowledgeContext":context}}} )).await
}
