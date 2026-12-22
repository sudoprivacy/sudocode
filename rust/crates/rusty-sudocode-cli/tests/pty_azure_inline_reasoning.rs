//! Real CLI -> local file tool -> compatible reasoning -> persisted answer.
//! Live acceptance verifies the configured Azure provider separately.
mod common;

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runtime::{ContentBlock, MessageRole, Session, SessionStore};
use serde_json::{json, Value};

struct Provider {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stopped: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Provider {
    fn new(model: &str, case: &str, nonce: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let captured = Arc::clone(&requests);
        let stop = Arc::clone(&stopped);
        let (model, case, nonce) = (model.to_owned(), case.to_owned(), nonce.to_owned());
        let thread = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        // Accepted sockets inherit the listener's mode on Windows.
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let (path, request) = read_request(&mut socket);
                        if let Some(mut capture) = request.clone() {
                            if !path.ends_with("/count_tokens") {
                                capture["_fixture_path"] = json!(path);
                                captured.lock().unwrap().push(capture);
                            }
                        }
                        if case == "model-not-found" && path.ends_with("/chat/completions") {
                            let body = json!({"error":{"type":"invalid_request_error",
                                "code":"model_not_found","message":"fixture model has no available channel"}}).to_string();
                            write!(socket,"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                            continue;
                        }
                        let (mime, body) = if path.contains("models") {
                            (
                                "application/json",
                                json!({"data":[{"id":model,"tool_calling_supported":true}]})
                                    .to_string(),
                            )
                        } else if path.ends_with("/count_tokens") {
                            ("application/json", json!({"input_tokens":1}).to_string())
                        } else {
                            let request = request.unwrap();
                            let has_result =
                                request["messages"].as_array().unwrap().iter().any(|m| {
                                    m["role"] == "tool"
                                        || m["content"].as_array().is_some_and(|blocks| {
                                            blocks.iter().any(|b| b["type"] == "tool_result")
                                        })
                                });
                            if has_result {
                                assert!(
                                    request.to_string().contains(&nonce),
                                    "actual local file contents must reach the provider"
                                );
                                answer(&model, &case, &nonce)
                            } else if case == "interleaved" {
                                ("text/event-stream", interleaved_calls(&model))
                            } else if case == "anthropic-error" {
                                let frames = [
                                    json!({"type":"message_start","message":{"id":"read-fixture","type":"message","model":model,"role":"assistant","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
                                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"read-local","name":"read_file","input":{}}}),
                                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"fixture.txt\"}"}}),
                                    json!({"type":"content_block_stop","index":0}),
                                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":1}}),
                                    json!({"type":"message_stop"}),
                                ];
                                (
                                    "text/event-stream",
                                    frames.iter().fold(String::new(), |mut fixture_text, f| {
                                        mock_anthropic_service::append_sse(
                                            &mut fixture_text,
                                            f["type"].as_str().unwrap(),
                                            f,
                                        );
                                        fixture_text
                                    }),
                                )
                            } else {
                                ("application/json", json!({"id":"read-fixture","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"read-local","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"fixture.txt\"}"}}]},"finish_reason":"tool_calls"}]}).to_string())
                            }
                        };
                        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            }
        });
        Self {
            url,
            requests,
            stopped,
            thread: Some(thread),
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        assert!(
            self.thread.take().unwrap().join().is_ok() || std::thread::panicking(),
            "provider fixture failed"
        );
    }
}

fn read_request(socket: &mut TcpStream) -> (String, Option<Value>) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    let end = loop {
        let count = socket.read(&mut buffer).unwrap();
        assert!(count > 0, "incomplete fixture HTTP headers");
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let header = String::from_utf8_lossy(&bytes[..end]);
    let path = header
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let length = header
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|n| n.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < end + length {
        let count = socket.read(&mut buffer).unwrap();
        assert!(count > 0, "incomplete fixture HTTP body");
        bytes.extend_from_slice(&buffer[..count]);
    }
    (
        path,
        (length > 0).then(|| serde_json::from_slice(&bytes[end..end + length]).unwrap()),
    )
}

fn answer(model: &str, case: &str, nonce: &str) -> (&'static str, String) {
    if let Some(case) = case.strip_prefix("reasoning-") {
        let (is_json, case) = case
            .strip_prefix("json-")
            .map_or((false, case), |case| (true, case));
        if is_json {
            let mut message = reasoning_fields(case, "校验 fixture\n最后一步");
            message["role"] = json!("assistant");
            message["content"] = json!(nonce);
            return (
                "application/json",
                json!({"id":"final","model":model,"choices":[{"index":0,"message":message,"finish_reason":"stop"}]}).to_string(),
            );
        }
        let mut body = String::new();
        for text in ["校验 ", "fixture\n", "最后一步"] {
            let delta = reasoning_fields(case, text);
            let chunk = json!({"id":"final","model":model,"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
            writeln!(body, "data: {chunk}\n").unwrap();
        }
        let chunk = json!({"id":"final","model":model,"choices":[{"index":0,"delta":{"content":nonce},"finish_reason":"stop"}]});
        write!(body, "data: {chunk}\n\ndata: [DONE]\n\n").unwrap();
        return ("text/event-stream", body);
    }
    if case == "anthropic-error" {
        return (
            "text/event-stream",
            format!(
                "event: error\ndata: {}\n\n",
                json!({"type":"error","error":{"type":"overloaded_error","message":"fixture upstream unavailable"}})
            ),
        );
    }
    let text = match case {
        "truncated" => "<think>fixture checked".to_owned(),
        "literal-prefix" => format!("<thimble>{nonce}"),
        "prefaced" => format!("The exact file contents are:\n\n{nonce}"),
        "empty" => format!("<think></think>{nonce}"),
        _ => format!("<think>校验 fixture</think>\n{nonce}"),
    };
    if matches!(case, "json" | "prefaced") {
        return ("application/json", json!({"id":"final","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]}).to_string());
    }
    let mut body = String::new();
    if matches!(case, "structured" | "structured-reasoning") {
        let field = if case == "structured" {
            "reasoning_content"
        } else {
            "reasoning"
        };
        let delta = json!({field: "structured fixture check"});
        let chunk = json!({"id":"final","model":model,"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let _ = std::fmt::Write::write_fmt(&mut body, format_args!("data: {chunk}\n\n"));
    }
    // A character per SSE frame splits both tag boundaries and exercises UTF-8.
    for ch in text.chars() {
        let chunk = json!({"id":"final","model":model,"choices":[{"index":0,"delta":{"content":ch.to_string()},"finish_reason":null}]});
        let _ = std::fmt::Write::write_fmt(&mut body, format_args!("data: {chunk}\n\n"));
    }
    let stop = json!({"id":"final","model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    let _ = std::fmt::Write::write_fmt(&mut body, format_args!("data: {stop}\n\ndata: [DONE]\n\n"));
    ("text/event-stream", body)
}

fn reasoning_fields(case: &str, text: &str) -> Value {
    match case {
        "current" => json!({"reasoning":text}),
        "legacy" => json!({"reasoning_content":text}),
        "both" => json!({"reasoning":text,"reasoning_content":"must not be duplicated"}),
        "null-current" => json!({"reasoning":null,"reasoning_content":text}),
        "empty-current" => json!({"reasoning":"","reasoning_content":text}),
        "null-legacy" => json!({"reasoning":text,"reasoning_content":null}),
        "none" => json!({}),
        "empty" => json!({"reasoning":"","reasoning_content":null}),
        _ => panic!("unknown reasoning fixture: {case}"),
    }
}

/// Real PTY -> local file tool -> OpenAI-compatible HTTP -> display and disk.
/// These deterministic wire-format cases run in CI; they do not claim live
/// vLLM model acceptance.
#[test]
fn openai_reasoning_fields_reach_the_terminal_and_session() {
    for case in [
        "current",
        "legacy",
        "both",
        "null-current",
        "empty-current",
        "null-legacy",
        "none",
        "empty",
        "json-current",
        "json-legacy",
        "json-both",
        "json-null-current",
        "json-empty-current",
    ] {
        let env = common::TestEnv::new("openai-reasoning-fields");
        if env.is_live() {
            return;
        }
        let nonce = format!("REASONING_FILE_{case}");
        std::fs::write(env.workspace_root().join("fixture.txt"), &nonce).unwrap();
        let model = "glm-fixture";
        let provider = Provider::new(model, &format!("reasoning-{case}"), &nonce);
        let path = env.config_home().join("sudocode.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["auth_modes"]["api-key"]["anthropic"]["baseUrl"] = json!(provider.url);
        config["models"]["claude-sonnet"]["providers"]["api-key"]["model"] = json!(model);
        config["models"]["claude-sonnet"]["providers"]["api-key"]["api"] =
            json!("openai-completions");
        std::fs::write(path, config.to_string()).unwrap();

        let mut cli = env.spawn(&["--permission-mode", "read-only"]);
        common::expect_input_line_cleared(&cli, common::DEFAULT_TIMEOUT, case);
        let before = common::turn_status_marker(&cli);
        cli.send("Read fixture.txt and report its contents.\r")
            .unwrap();
        let has_thinking = !matches!(case, "none" | "empty");
        if has_thinking {
            cli.expect("校验 fixture").expect(case);
            // The lead is styled apart from the text: check the rendered row.
            common::expect_screen(
                &cli,
                |screen| {
                    screen
                        .lines()
                        .any(|line| line.starts_with("✻ 校验 fixture"))
                },
                common::DEFAULT_TIMEOUT,
                case,
            );
            cli.expect("最后一步").unwrap();
        }
        cli.expect(&nonce).unwrap();
        // `/exit` during the turn would interrupt it; wait for the turn to finish.
        common::expect_turn_complete_after(&cli, &before, common::DEFAULT_TIMEOUT, case);
        common::expect_input_line_cleared(&cli, common::DEFAULT_TIMEOUT, case);
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0, "{case}: CLI exit");

        let store = SessionStore::from_cwd(env.workspace_root()).unwrap();
        let sessions = store.list_sessions().unwrap();
        let session = Session::load_from_path(&sessions[0].path).unwrap();
        assert!(session
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|b| matches!(b,
            ContentBlock::ToolResult {output,is_error:false,..} if output.contains(&nonce))));
        let blocks = &session.messages().last().unwrap().blocks;
        let thinking: Vec<_> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            thinking,
            if has_thinking {
                vec!["校验 fixture\n最后一步"]
            } else {
                vec![]
            },
            "{case}: preserve reasoning once, separately from the answer",
        );
        let text: String = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, nonce, "{case}: preserve the actual file answer");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{case}: no hidden retries");
        assert!(requests
            .iter()
            .all(|r| r["model"] == model && r["stream"] == true));
    }
}

#[test]
fn azure_envelopes_preserve_file_answers_and_literal_text() {
    for case in [
        "stream",
        "json",
        "prefaced",
        "structured",
        "structured-reasoning",
        "ordinary",
        "literal-prefix",
        "empty",
        "truncated",
        "anthropic-error",
    ] {
        let env = common::TestEnv::new("azure-inline-reasoning");
        if env.is_live() {
            return;
        } // Real provider acceptance uses pty_model_compat.
        let nonce = format!(
            "AZURE_FILE_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::fs::write(env.workspace_root().join("fixture.txt"), &nonce).unwrap();
        let model = if case == "ordinary" {
            "gpt-fixture"
        } else {
            "deepseek-v3.2-azure"
        };
        let provider = Provider::new(model, case, &nonce);
        configure_provider(
            &env,
            &provider,
            model,
            if case == "anthropic-error" {
                "anthropic-messages"
            } else {
                "openai-completions"
            },
        );
        let mut cli = env.spawn(&[
            "-p",
            "Read fixture.txt and report its contents.",
            "--permission-mode",
            "read-only",
            "--output-format",
            "json",
        ]);
        if case == "truncated" {
            cli.expect("missing its closing tag").unwrap();
        } else if case == "anthropic-error" {
            cli.expect("fixture upstream unavailable").unwrap();
        }
        let code = cli.expect_eof().unwrap();
        assert_eq!(
            code == 0,
            !matches!(case, "truncated" | "anthropic-error"),
            "{case}: unexpected CLI result"
        );
        let store = SessionStore::from_cwd(env.workspace_root()).unwrap();
        let sessions = store.list_sessions().unwrap();
        let session = Session::load_from_path(&sessions[0].path).unwrap();
        assert_azure_session_answer(&session, case, &nonce);
        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "{case}: no hidden retries; routes={:?}",
            requests
                .iter()
                .map(|r| &r["_fixture_path"])
                .collect::<Vec<_>>()
        );
        assert!(requests.iter().all(|r| r["model"] == model));
    }
}

// One finish_reason can close several outstanding calls. Reverse the order of
// their argument tails so ignoring the provider's block index crosses the IDs.
fn interleaved_calls(model: &str) -> String {
    let mut body = String::new();
    for delta in [
        json!({"tool_calls":[
            {"index":0,"id":"left","type":"function","function":{"name":"read_file","arguments":r#"{"path":""#}},
            {"index":1,"id":"right","type":"function","function":{"name":"read_file","arguments":r#"{"path":""#}}
        ]}),
        json!({"tool_calls":[{"index":1,"function":{"arguments":r#"right.txt"}"#}}]}),
        json!({"tool_calls":[{"index":0,"function":{"arguments":r#"left.txt"}"#}}]}),
        json!({}),
    ] {
        let finish = delta.get("tool_calls").is_none().then_some("tool_calls");
        let chunk = json!({"id":"interleaved","model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        writeln!(body, "data: {chunk}\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    body
}

#[test]
fn interleaved_tool_arguments_stay_bound_to_their_own_call_ids() {
    let env = common::TestEnv::new_mock("interleaved-calls");
    let model = "gpt-fixture";
    let provider = Provider::new(model, "interleaved", "LEFT_PAYLOAD");
    configure_provider(&env, &provider, model, "openai-completions");
    std::fs::write(env.workspace_root().join("left.txt"), "LEFT_PAYLOAD").unwrap();
    std::fs::write(env.workspace_root().join("right.txt"), "RIGHT_PAYLOAD").unwrap();
    let mut cli = env.spawn(&[
        "-p",
        "Read the two local files.",
        "--permission-mode",
        "read-only",
        "--output-format",
        "json",
    ]);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    for (id, payload) in [("left", "LEFT_PAYLOAD"), ("right", "RIGHT_PAYLOAD")] {
        let result = messages
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .expect("both invocations must run");
        assert!(
            result["content"].to_string().contains(payload),
            "{id}: {result}"
        );
    }
}

fn configure_provider(env: &common::TestEnv, provider: &Provider, model: &str, api: &str) {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["auth_modes"]["api-key"]["anthropic"]["baseUrl"] = json!(provider.url);
    config["models"]["claude-sonnet"]["providers"]["api-key"]["model"] = json!(model);
    config["models"]["claude-sonnet"]["providers"]["api-key"]["api"] = json!(api);
    std::fs::write(path, config.to_string()).unwrap();
}

#[test]
fn missing_provider_model_exits_without_replaying_or_fabricating_an_answer() {
    let env = common::TestEnv::new_mock("azure-missing-model");
    let model = "deepseek-v3.2-azure";
    let provider = Provider::new(model, "model-not-found", "UNUSED_MODEL_ANSWER");
    configure_provider(&env, &provider, model, "openai-completions");
    let mut cli = env.spawn(&[
        "-p",
        "Read fixture.txt and report its contents.",
        "--permission-mode",
        "read-only",
        "--output-format",
        "json",
    ]);
    let code = cli.expect_eof().unwrap_or_else(|error| {
        panic!(
            "provider refusal did not terminate: {error}\n{}",
            common::screen_tail(&cli, 6000)
        )
    });
    let screen = common::screen_tail(&cli, 6000);
    assert_ne!(code, 0, "{screen}");
    assert!(screen.contains("model_not_found"), "{screen}");
    assert!(!screen.contains("UNUSED_MODEL_ANSWER"), "{screen}");
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "an unavailable model is not replayable");
    assert_eq!(requests[0]["model"], model);
    assert_eq!(requests[0]["_fixture_path"], "/chat/completions");
}

#[test]
fn azure_live_file_roundtrip_has_a_final_answer() {
    let env = common::TestEnv::new("azure-live-file");
    if env.is_mock() {
        eprintln!("SKIP: real Azure provider acceptance requires SCODE_TEST_BACKEND=live");
        return;
    }
    let nonce = format!(
        "AZURE_LIVE_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    std::fs::write(env.workspace_root().join("fixture.txt"), &nonce).unwrap();
    let mut cli = env.spawn(&[
        "-p",
        "Read fixture.txt with read_file. Reply with the exact file contents and nothing else.",
        "--permission-mode",
        "read-only",
        "--output-format",
        "json",
    ]);
    // Wait once for the whole read/model/answer journey. The stored tool result
    // and final answer below verify the file contents independently of the PTY.
    cli.set_default_timeout(Duration::from_mins(5));
    let code = cli.expect_eof().unwrap_or_else(|error| {
        panic!(
            "live file workflow did not finish: {error}\n{}",
            common::screen_tail(&cli, 6000)
        )
    });
    assert_eq!(code, 0, "{}", common::screen_tail(&cli, 6000));
    let store = SessionStore::from_cwd(env.workspace_root()).unwrap();
    let sessions = store.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    let session = Session::load_from_path(&sessions[0].path).unwrap();
    let results: Vec<_> = session
        .messages()
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                output, is_error, ..
            } => Some((output, *is_error)),
            _ => None,
        })
        .collect();
    assert!(
        results
            .iter()
            .any(|(output, error)| !error && output.contains(&nonce)),
        "no actual file result"
    );
    assert!(
        results.iter().all(|(_, error)| !error),
        "provider recovered from a failed tool"
    );
    let final_message = session
        .messages()
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::Assistant)
        .unwrap();
    let text: String = final_message
        .blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_final_file_answer(&text, &nonce);
    let thinking = final_message
        .blocks
        .iter()
        .filter(|b| matches!(b, ContentBlock::Thinking { .. }))
        .count();
    eprintln!("LIVE AZURE FILE PASS: persisted contents verified; thinking blocks={thinking}");
}

fn assert_final_file_answer(text: &str, nonce: &str) {
    // Live models can add an introduction. Require the fresh file answer and
    // keep reasoning envelopes out of the text that users receive.
    assert_eq!(
        text.matches(nonce).count(),
        1,
        "final answer must include the fresh file contents exactly once"
    );
    let answer = text.to_ascii_lowercase();
    for envelope in ["<think>", "</think>", "<thinking>", "</thinking>"] {
        assert!(
            !answer.contains(envelope),
            "final answer must not include a reasoning envelope"
        );
    }
}

fn assert_azure_session_answer(session: &Session, case: &str, nonce: &str) {
    assert!(session.messages().iter().flat_map(|m| &m.blocks).any(|b| matches!(b,ContentBlock::ToolResult {output,is_error:false,..} if output.contains(nonce))));
    if case == "anthropic-error" {
        assert_eq!(
            session.messages().iter().filter(|message| message.role == MessageRole::Assistant).count(),
            1,
            "{case}: only the assistant message that requested the completed tool belongs in history"
        );
        assert!(session.messages().last().is_some_and(|message| message.blocks.iter().any(|block| {
            matches!(block, ContentBlock::ToolResult { output, is_error: false, .. } if output.contains(nonce))
        })));
        return;
    }
    let final_message = session
        .messages()
        .iter()
        .rev()
        .find(|m| m.role == MessageRole::Assistant)
        .unwrap();
    let text: String = final_message
        .blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let thinking: String = final_message
        .blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
            _ => None,
        })
        .collect();
    match case {
        "stream" | "json" => assert_eq!(thinking, "校验 fixture"),
        "structured" | "structured-reasoning" => {
            assert_eq!(thinking, "structured fixture check");
        }
        "truncated" => {}
        _ => assert!(thinking.is_empty(), "{case}: unexpected reasoning"),
    }
    if case == "truncated" {
        assert_eq!(
            text.trim(),
            "[Provider stream failed; unfinished tool calls were cancelled.]"
        );
        assert!(!text.contains("fixture checked") && !text.contains(nonce));
    } else if case == "prefaced" {
        assert_eq!(text, format!("The exact file contents are:\n\n{nonce}"));
        assert_final_file_answer(&text, nonce);
    } else if matches!(case, "structured" | "structured-reasoning" | "ordinary") {
        assert_eq!(text, format!("<think>校验 fixture</think>\n{nonce}"));
    } else if case == "literal-prefix" {
        assert_eq!(text, format!("<thimble>{nonce}"));
    } else {
        assert_eq!(text.trim(), nonce);
    }
}
