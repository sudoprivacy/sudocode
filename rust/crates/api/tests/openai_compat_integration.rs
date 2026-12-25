use std::collections::HashMap;
use std::sync::Arc;

use api::{
    ApiError, ApiFormat, ContentBlockDelta, ContentBlockDeltaEvent, ContentBlockStartEvent,
    ContentBlockStopEvent, Credential, InputContentBlock, InputMessage, MessageDeltaEvent,
    MessageRequest, OpenAiCompatClient, OpenAiCompatConfig, OutputContentBlock, ProviderClient,
    ProviderKind, ResolvedProvider, StreamEvent, ToolChoice, ToolDefinition,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[tokio::test]
async fn send_message_uses_openai_compatible_endpoint_and_auth() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let body = concat!(
        "{",
        "\"id\":\"chatcmpl_test\",",
        "\"model\":\"grok-3\",",
        "\"choices\":[{",
        "\"message\":{\"role\":\"assistant\",\"content\":\"Hello from Grok\",\"tool_calls\":[]},",
        "\"finish_reason\":\"stop\"",
        "}],",
        "\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5}",
        "}"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;

    let client = OpenAiCompatClient::new("xai-test-key", OpenAiCompatConfig::xai())
        .with_base_url(server.base_url());
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    assert_eq!(response.model, "grok-3");
    assert_eq!(response.total_tokens(), 16);
    assert_eq!(
        response.content,
        vec![OutputContentBlock::Text {
            text: "Hello from Grok".to_string(),
        }]
    );

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(request.path, "/chat/completions");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer xai-test-key")
    );
    let body: serde_json::Value = serde_json::from_str(&request.body).expect("json body");
    assert_eq!(body["tools"][0]["function"]["strict"], json!(false));
    assert_eq!(body["model"], json!("grok-3"));
    assert_eq!(body["messages"][0]["role"], json!("system"));
    assert_eq!(body["tools"][0]["type"], json!("function"));
}

#[tokio::test]
async fn send_message_blocks_oversized_xai_requests_before_the_http_call() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", "{}")],
    )
    .await;

    let client = OpenAiCompatClient::new("xai-test-key", OpenAiCompatConfig::xai())
        .with_base_url(server.base_url());
    let error = client
        .send_message(
            &MessageRequest {
                model: "grok-3".to_string(),
                max_tokens: 64_000,
                messages: vec![InputMessage {
                    role: "user".to_string(),
                    content: vec![InputContentBlock::Text {
                        text: "x".repeat(300_000),
                    }],
                }],
                system: Some("Keep the answer short.".to_string()),
                tools: None,
                tool_choice: None,
                stream: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("oversized request should fail local context-window preflight");

    assert!(matches!(error, ApiError::ContextWindowExceeded { .. }));
    assert!(
        state.lock().await.is_empty(),
        "preflight failure should avoid any upstream HTTP request"
    );
}

#[tokio::test]
async fn send_message_accepts_full_chat_completions_endpoint_override() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let body = concat!(
        "{",
        "\"id\":\"chatcmpl_full_endpoint\",",
        "\"model\":\"grok-3\",",
        "\"choices\":[{",
        "\"message\":{\"role\":\"assistant\",\"content\":\"Endpoint override works\",\"tool_calls\":[]},",
        "\"finish_reason\":\"stop\"",
        "}],",
        "\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}",
        "}"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;

    let endpoint_url = format!("{}/chat/completions", server.base_url());
    let client = OpenAiCompatClient::new("xai-test-key", OpenAiCompatConfig::xai())
        .with_base_url(endpoint_url);
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    assert_eq!(response.total_tokens(), 10);

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(request.path, "/chat/completions");
}

#[tokio::test]
async fn stream_message_normalizes_text_and_multiple_tool_calls() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sse = concat!(
        "data: {\"id\":\"chatcmpl_stream\",\"model\":\"grok-3\",\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl_stream\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"weather\",\"arguments\":\"{\\\"city\\\":\\\"Paris\\\"}\"}},{\"index\":1,\"id\":\"call_2\",\"function\":{\"name\":\"clock\",\"arguments\":\"{\\\"zone\\\":\\\"UTC\\\"}\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl_stream\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "text/event-stream",
            sse,
            &[("x-request-id", "req_grok_stream")],
        )],
    )
    .await;

    let client = OpenAiCompatClient::new("xai-test-key", OpenAiCompatConfig::xai())
        .with_base_url(server.base_url());
    let mut stream = client
        .stream_message(&sample_request(false), None)
        .await
        .expect("stream should start");

    assert_eq!(stream.request_id(), Some("req_grok_stream"));

    let mut events = Vec::new();
    while let Some(event) = stream.next_event().await.expect("event should parse") {
        events.push(event);
    }

    assert!(matches!(events[0], StreamEvent::MessageStart(_)));
    assert!(matches!(
        events[1],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            content_block: OutputContentBlock::Text { .. },
            ..
        })
    ));
    assert!(matches!(
        events[2],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            delta: ContentBlockDelta::TextDelta { .. },
            ..
        })
    ));
    assert!(matches!(
        events[3],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            index: 1,
            content_block: OutputContentBlock::ToolUse { .. },
        })
    ));
    assert!(matches!(
        events[4],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            index: 1,
            delta: ContentBlockDelta::InputJsonDelta { .. },
        })
    ));
    assert!(matches!(
        events[5],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            index: 2,
            content_block: OutputContentBlock::ToolUse { .. },
        })
    ));
    assert!(matches!(
        events[6],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            index: 2,
            delta: ContentBlockDelta::InputJsonDelta { .. },
        })
    ));
    assert!(matches!(
        events[7],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 1 })
    ));
    assert!(matches!(
        events[8],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 2 })
    ));
    assert!(matches!(
        events[9],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
    ));
    assert!(matches!(events[10], StreamEvent::MessageDelta(_)));
    assert!(matches!(events[11], StreamEvent::MessageStop(_)));

    let captured = state.lock().await;
    let request = captured.first().expect("captured request");
    assert_eq!(request.path, "/chat/completions");
    assert!(request.body.contains("\"stream\":true"));
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn openai_streaming_requests_opt_into_usage_chunks() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sse = concat!(
        "data: {\"id\":\"\",\"model\":\"\",\"choices\":[{\"content_filter_result\":{\"error\":{\"code\":\"content_filter_error\",\"message\":\"The contents are not filtered\"}},\"content_filter_results\":{},\"finish_reason\":null,\"index\":0}]}\n\n",
        "data: {\"id\":\"chatcmpl_openai_stream\",\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n",
        "data: {\"id\":\"\",\"model\":\"\",\"choices\":[{\"index\":0,\"finish_reason\":null,\"content_filter_results\":{},\"content_filter_offsets\":{\"check_offset\":2,\"start_offset\":0,\"end_offset\":2}}]}\n\n",
        "data: {\"id\":\"chatcmpl_openai_stream\",\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"chatcmpl_openai_stream\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}\n\n",
        "data: {\"id\":\"\",\"model\":\"\",\"choices\":[{\"delta\":null,\"finish_reason\":null,\"content_filter_results\":{}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "text/event-stream",
            sse,
            &[("x-request-id", "req_openai_stream")],
        )],
    )
    .await;

    let client = OpenAiCompatClient::new("openai-test-key", OpenAiCompatConfig::openai())
        .with_base_url(server.base_url());
    let mut stream = client
        .stream_message(&sample_request(false), None)
        .await
        .expect("stream should start");

    assert_eq!(stream.request_id(), Some("req_openai_stream"));

    let mut events = Vec::new();
    while let Some(event) = stream.next_event().await.expect("event should parse") {
        events.push(event);
    }

    assert_eq!(events.len(), 6, "annotations must not emit provider events");
    assert!(matches!(events[0], StreamEvent::MessageStart(_)));
    if let StreamEvent::MessageStart(event) = &events[0] {
        assert_eq!(event.message.id, "chatcmpl_openai_stream");
        assert_eq!(event.message.model, "gpt-5");
    }
    assert!(matches!(
        events[1],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            content_block: OutputContentBlock::Text { .. },
            ..
        })
    ));
    assert!(matches!(
        events[2],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            delta: ContentBlockDelta::TextDelta { .. },
            ..
        })
    ));
    assert!(matches!(
        events[3],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
    ));
    assert!(matches!(
        events[4],
        StreamEvent::MessageDelta(MessageDeltaEvent { .. })
    ));
    assert!(matches!(events[5], StreamEvent::MessageStop(_)));

    match &events[4] {
        StreamEvent::MessageDelta(MessageDeltaEvent { usage, .. }) => {
            assert_eq!(usage.input_tokens, 9);
            assert_eq!(usage.output_tokens, 4);
        }
        other => panic!("expected message delta, got {other:?}"),
    }

    let captured = state.lock().await;
    let request = captured.first().expect("captured request");
    assert_eq!(request.path, "/chat/completions");
    let body: serde_json::Value = serde_json::from_str(&request.body).expect("json body");
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
}

#[tokio::test]
async fn azure_annotation_terminal_preserves_content_filter_stop_reason() {
    let partial = "data: {\"id\":\"filtered\",\"model\":\"gpt-5\",\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
    for prefix in ["", partial] {
        let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let terminal = concat!(
        "data: {\"id\":\"\",\"model\":\"\",\"choices\":[{\"index\":0,\"finish_reason\":\"content_filter\",\"content_filter_results\":{\"violence\":{\"filtered\":true}}}]}\n\n",
        "data: [DONE]\n\n"
    );
        let sse = format!("{prefix}{terminal}");
        let server = spawn_server(
            state,
            vec![http_response("200 OK", "text/event-stream", &sse)],
        )
        .await;
        let client = OpenAiCompatClient::new("openai-test-key", OpenAiCompatConfig::openai())
            .with_base_url(server.base_url());
        let mut stream = client
            .stream_message(&sample_request(false), None)
            .await
            .expect("stream should start");
        let mut stop_reason = None;
        let mut stops = 0;
        while let Some(event) = stream.next_event().await.expect("annotation should parse") {
            match event {
                StreamEvent::MessageDelta(event) => stop_reason = event.delta.stop_reason,
                StreamEvent::MessageStop(_) => stops += 1,
                _ => {}
            }
        }
        assert_eq!(stop_reason.as_deref(), Some("content_filter"));
        assert_eq!(stops, 1);
    }
}

#[tokio::test]
async fn send_message_uses_responses_endpoint_when_configured() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sse = concat!(
        "event: response.created\n",
        "data: {\"id\":\"resp_test\",\"model\":\"gpt-5.5\"}\n\n",
        "event: response.content_part.added\n",
        "data: {}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"delta\":\"Hello from Responses\"}\n\n",
        "event: response.output_text.done\n",
        "data: {}\n\n",
        "event: response.completed\n",
        "data: {\"response\":{\"usage\":{\"input_tokens\":11,\"output_tokens\":5}}}\n\n"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "text/event-stream",
            sse,
            &[("x-request-id", "req_responses_send")],
        )],
    )
    .await;

    let client = OpenAiCompatClient::new("openai-test-key", OpenAiCompatConfig::openai())
        .with_api_format(ApiFormat::OpenAiResponses)
        .with_base_url(server.base_url());
    let mut input = sample_request(false);
    input.tools.as_mut().expect("sample tools")[0].input_schema["properties"]["units"] =
        json!({"type": "string", "enum": ["celsius", "fahrenheit"]});
    let response = client
        .send_message(&input, None)
        .await
        .expect("responses request should succeed");

    assert_eq!(response.model, "gpt-5.5");
    assert_eq!(response.total_tokens(), 16);
    assert_eq!(
        response.content,
        vec![OutputContentBlock::Text {
            text: "Hello from Responses".to_string(),
        }]
    );
    assert_eq!(response.request_id.as_deref(), Some("req_responses_send"));

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(request.path, "/responses");
    let body: serde_json::Value = serde_json::from_str(&request.body).expect("json body");
    assert_eq!(body["model"], json!("grok-3"));
    assert_eq!(body["input"][0]["role"], json!("user"));
    assert_eq!(body["instructions"], json!("Use tools when needed"));
    assert_eq!(body["tools"][0]["type"], json!("function"));
    assert_eq!(body["tools"][0]["strict"], json!(false));
    assert_eq!(body["tools"][0]["parameters"]["required"], json!(["city"]));
    assert_eq!(
        body["tools"][0]["parameters"]["properties"]["units"],
        json!({"type": "string", "enum": ["celsius", "fahrenheit"]})
    );
    assert_eq!(body["tool_choice"], json!("auto"));
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["max_output_tokens"], json!(64));
}

#[tokio::test]
async fn stream_message_normalizes_responses_text_and_tool_calls() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sse = concat!(
        "event: response.created\n",
        "data: {\"id\":\"resp_stream\",\"model\":\"gpt-5.5\"}\n\n",
        "event: response.content_part.added\n",
        "data: {}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"delta\":\"Hello\"}\n\n",
        "event: response.output_text.done\n",
        "data: {}\n\n",
        "event: response.output_item.added\n",
        "data: {\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"weather\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"output_index\":0,\"delta\":\"{\\\"city\\\":\\\"Paris\\\"}\"}\n\n",
        "event: response.function_call_arguments.done\n",
        "data: {\"output_index\":0}\n\n",
        "event: response.completed\n",
        "data: {\"response\":{\"usage\":{\"input_tokens\":9,\"output_tokens\":4}}}\n\n"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "text/event-stream",
            sse,
            &[("x-request-id", "req_responses_stream")],
        )],
    )
    .await;

    let client = OpenAiCompatClient::new("openai-test-key", OpenAiCompatConfig::openai())
        .with_api_format(ApiFormat::OpenAiResponses)
        .with_base_url(server.base_url());
    let mut stream = client
        .stream_message(&sample_request(false), None)
        .await
        .expect("responses stream should start");

    assert_eq!(stream.request_id(), Some("req_responses_stream"));

    let mut events = Vec::new();
    while let Some(event) = stream.next_event().await.expect("event should parse") {
        events.push(event);
    }

    assert!(matches!(events[0], StreamEvent::MessageStart(_)));
    assert!(matches!(
        events[1],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            index: 0,
            content_block: OutputContentBlock::Text { .. }
        })
    ));
    assert!(matches!(
        events[2],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            index: 0,
            delta: ContentBlockDelta::TextDelta { .. }
        })
    ));
    assert!(matches!(
        events[3],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
    ));
    assert!(matches!(
        events[4],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            index: 1,
            content_block: OutputContentBlock::ToolUse { .. }
        })
    ));
    assert!(matches!(
        events[5],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            index: 1,
            delta: ContentBlockDelta::InputJsonDelta { .. }
        })
    ));
    assert!(matches!(
        events[6],
        StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 1 })
    ));
    assert!(matches!(
        events[7],
        StreamEvent::MessageDelta(MessageDeltaEvent { .. })
    ));
    assert!(matches!(events[8], StreamEvent::MessageStop(_)));

    match &events[7] {
        StreamEvent::MessageDelta(MessageDeltaEvent { usage, .. }) => {
            assert_eq!(usage.input_tokens, 9);
            assert_eq!(usage.output_tokens, 4);
        }
        other => panic!("expected message delta, got {other:?}"),
    }

    let captured = state.lock().await;
    let request = captured.first().expect("captured request");
    assert_eq!(request.path, "/responses");
    let body: serde_json::Value = serde_json::from_str(&request.body).expect("json body");
    assert_eq!(body["stream"], json!(true));
    assert!(body.get("messages").is_none());
    assert!(body.get("input").is_some());
}

#[tokio::test]
async fn provider_client_dispatches_xai_requests() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            "{\"id\":\"chatcmpl_provider\",\"model\":\"grok-3\",\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"Through provider client\",\"tool_calls\":[]},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}",
        )],
    )
    .await;
    let resolved = ResolvedProvider {
        kind: ProviderKind::Xai,
        api_format: ApiFormat::OpenAiCompletions,
        base_url: server.base_url(),
        credential: Credential::ApiKey("xai-test-key".to_string()),
        model_id: "grok-3".to_string(),
        extra_body: serde_json::Map::new(),
        cache_ttl_1h: None,
    };
    let client = ProviderClient::from_resolved(&resolved, None)
        .expect("xAI provider client should be constructed");
    assert!(matches!(client, ProviderClient::Xai(_)));

    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("provider-dispatched request should succeed");

    assert_eq!(response.total_tokens(), 13);

    let captured = state.lock().await;
    let request = captured.first().expect("captured request");
    assert_eq!(request.path, "/chat/completions");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer xai-test-key")
    );
}

// ──────────────────────────────────────────────────────────────────────
// Per-model `extraBody` (sudocode.json `models.<alias>.extraBody`)
// ──────────────────────────────────────────────────────────────────────

/// Baseline: a client with no configured extra body sends exactly the
/// fields it sent before the feature existed. Guards the "absent =>
/// zero wire change" contract for every existing user.
#[tokio::test]
async fn extra_body_absent_leaves_payload_untouched() {
    let (state, _server, body) = capture_chat_completion_body(serde_json::Map::new()).await;
    drop(state);

    let mut keys = body
        .as_object()
        .expect("payload object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "max_tokens",
            "messages",
            "model",
            "stream",
            "tool_choice",
            "tools",
        ]
    );
}

/// Configured fields reach the wire verbatim, whatever their JSON type.
#[tokio::test]
async fn extra_body_fields_are_merged_into_the_request() {
    let extra = json!({
        "enable_thinking": false,
        "thinking_budget": 0,
        "top_k": 20,
        "repetition_penalty": 1.05,
        "response_format": {"type": "text"},
        "stop_sequences": ["<eot>"],
        "trace": null,
    });
    let extra = extra.as_object().expect("object literal").clone();
    let (_state, _server, body) = capture_chat_completion_body(extra.clone()).await;

    for (key, value) in &extra {
        assert_eq!(
            &body[key.as_str()],
            value,
            "field {key} should reach the wire"
        );
    }
    // The computed payload is still intact alongside the additions.
    assert_eq!(body["model"], json!("grok-3"));
    assert_eq!(body["max_tokens"], json!(64));
}

/// The precedence rule: `extraBody` is additive. Fields sudocode computes
/// itself win, so a bad config can never corrupt the request.
#[tokio::test]
async fn extra_body_cannot_override_computed_fields() {
    let extra = json!({
        "model": "hijacked-model",
        "messages": [],
        "stream": true,
        "max_tokens": 999_999,
        "tools": [],
        "tool_choice": "none",
        "enable_thinking": false,
    });
    let extra = extra.as_object().expect("object literal").clone();
    let (_state, _server, body) = capture_chat_completion_body(extra).await;

    assert_eq!(body["model"], json!("grok-3"));
    assert_eq!(body["max_tokens"], json!(64));
    assert_eq!(body["stream"], json!(false));
    assert_eq!(body["messages"][0]["role"], json!("system"));
    assert_eq!(body["tools"][0]["function"]["name"], json!("weather"));
    assert_eq!(body["tool_choice"], json!("auto"));
    // The non-reserved field in the same object still lands.
    assert_eq!(body["enable_thinking"], json!(false));
}

/// `models.<alias>.extraBody` is carried by provider resolution, so two
/// models in one config get different request bodies — the reason the
/// setting hangs off the model entry rather than a process-wide flag.
#[test]
fn resolve_provider_from_config_carries_per_model_extra_body() {
    use std::collections::BTreeMap;

    use api::{
        resolve_provider_from_config, AuthMode, ModelConfigEntry, ModelProviderMapping,
        ProviderConnectionConfig, SudoCodeConfig,
    };

    let mut providers = BTreeMap::new();
    providers.insert(
        "api-key".to_string(),
        ModelProviderMapping {
            provider: "dashscope".to_string(),
            model: "qwen3.7-flash".to_string(),
            api: Some("openai-completions".to_string()),
        },
    );
    let mut thinking_off = ModelConfigEntry {
        alias: "qwen-fast".to_string(),
        name: "qwen3.7-flash".to_string(),
        input: vec!["text".to_string()],
        providers: providers.clone(),
        ..Default::default()
    };
    thinking_off
        .extra_body
        .insert("enable_thinking".to_string(), json!(false));

    let mut deep_providers = BTreeMap::new();
    deep_providers.insert(
        "api-key".to_string(),
        ModelProviderMapping {
            provider: "dashscope".to_string(),
            model: "qwen3.8-max".to_string(),
            api: Some("openai-completions".to_string()),
        },
    );
    let deep = ModelConfigEntry {
        alias: "qwen-deep".to_string(),
        name: "qwen3.8-max".to_string(),
        input: vec!["text".to_string()],
        providers: deep_providers,
        ..Default::default()
    };

    let mut models = BTreeMap::new();
    models.insert("qwen-fast".to_string(), thinking_off);
    models.insert("qwen-deep".to_string(), deep);

    let mut api_key_mode = BTreeMap::new();
    api_key_mode.insert(
        "dashscope".to_string(),
        ProviderConnectionConfig {
            base_url: "https://dashscope.example/compatible-mode/v1".to_string(),
            api_key: Some("test-key".to_string()),
            api_key_env: None,
            token: None,
            token_env: None,
            auth_file: None,
        },
    );
    let mut auth_modes = BTreeMap::new();
    auth_modes.insert("api-key".to_string(), api_key_mode);

    let config = SudoCodeConfig {
        auth_modes,
        models,
        ..Default::default()
    };

    let fast = resolve_provider_from_config("qwen-fast", Some(AuthMode::ApiKey), &config)
        .expect("fast model resolves");
    assert_eq!(fast.extra_body.get("enable_thinking"), Some(&json!(false)));

    let deep = resolve_provider_from_config("qwen-deep", Some(AuthMode::ApiKey), &config)
        .expect("deep model resolves");
    assert!(
        deep.extra_body.is_empty(),
        "a model without extraBody keeps an empty map: {:?}",
        deep.extra_body
    );
}

/// Drives one `/chat/completions` round-trip through `ProviderClient` with
/// the given `extraBody` attached to the resolved model, and returns the
/// JSON body the server saw.
async fn capture_chat_completion_body(
    extra_body: serde_json::Map<String, serde_json::Value>,
) -> (
    Arc<Mutex<Vec<CapturedRequest>>>,
    TestServer,
    serde_json::Value,
) {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            "{\"id\":\"chatcmpl_extra\",\"model\":\"grok-3\",\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"ok\",\"tool_calls\":[]},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}",
        )],
    )
    .await;

    let resolved = ResolvedProvider {
        kind: ProviderKind::Xai,
        api_format: ApiFormat::OpenAiCompletions,
        base_url: server.base_url(),
        credential: Credential::ApiKey("xai-test-key".to_string()),
        model_id: "grok-3".to_string(),
        extra_body,
        cache_ttl_1h: None,
    };
    let client = ProviderClient::from_resolved(&resolved, None).expect("client should build");
    client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    let body = {
        let captured = state.lock().await;
        let request = captured.first().expect("server should capture request");
        serde_json::from_str::<serde_json::Value>(&request.body).expect("json body")
    };
    (state, server, body)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedRequest {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct TestServer {
    base_url: String,
    join_handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    fn base_url(&self) -> String {
        self.base_url.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.join_handle.abort();
    }
}

async fn spawn_server(
    state: Arc<Mutex<Vec<CapturedRequest>>>,
    responses: Vec<String>,
) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("listener addr");
    let join_handle = tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buffer = Vec::new();
            let mut header_end = None;
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.expect("read request");
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(position) = find_header_end(&buffer) {
                    header_end = Some(position);
                    break;
                }
            }

            let header_end = header_end.expect("headers should exist");
            let (header_bytes, remaining) = buffer.split_at(header_end);
            let header_text = String::from_utf8(header_bytes.to_vec()).expect("utf8 headers");
            let mut lines = header_text.split("\r\n");
            let request_line = lines.next().expect("request line");
            let path = request_line
                .split_whitespace()
                .nth(1)
                .expect("path")
                .to_string();
            let mut headers = HashMap::new();
            let mut content_length = 0_usize;
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                let (name, value) = line.split_once(':').expect("header");
                let value = value.trim().to_string();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().expect("content length");
                }
                headers.insert(name.to_ascii_lowercase(), value);
            }

            let mut body = remaining[4..].to_vec();
            while body.len() < content_length {
                let mut chunk = vec![0_u8; content_length - body.len()];
                let read = socket.read(&mut chunk).await.expect("read body");
                if read == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..read]);
            }

            state.lock().await.push(CapturedRequest {
                path,
                headers,
                body: String::from_utf8(body).expect("utf8 body"),
            });

            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        }
    });

    TestServer {
        base_url: format!("http://{address}"),
        join_handle,
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn http_response(status: &str, content_type: &str, body: &str) -> String {
    http_response_with_headers(status, content_type, body, &[])
}

fn http_response_with_headers(
    status: &str,
    content_type: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> String {
    let mut extra_headers = String::new();
    for (name, value) in headers {
        use std::fmt::Write as _;
        write!(&mut extra_headers, "{name}: {value}\r\n").expect("header write");
    }
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn sample_request(stream: bool) -> MessageRequest {
    MessageRequest {
        model: "grok-3".to_string(),
        max_tokens: 64,
        messages: vec![InputMessage {
            role: "user".to_string(),
            content: vec![InputContentBlock::Text {
                text: "Say hello".to_string(),
            }],
        }],
        system: Some("Use tools when needed".to_string()),
        tools: Some(vec![ToolDefinition {
            name: "weather".to_string(),
            description: Some("Fetches weather".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }),
            defer_loading: false,
        }]),
        tool_choice: Some(ToolChoice::Auto),
        stream,
        ..Default::default()
    }
}

/// Exercise the real serializers and HTTP boundary after a mixed tool batch.
/// Images must not interleave the tool replies or turn into base64 tool text.
#[tokio::test]
async fn image_feedback_follows_all_tool_results_on_chat_and_responses_wire() {
    use runtime::{ContentBlock, ConversationMessage};
    for responses in [false, true] {
        let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let response = if responses {
            http_response("200 OK", "text/event-stream", concat!(
                "event: response.created\ndata: {\"id\":\"resp_image\",\"model\":\"gpt-5.5\"}\n\n",
                "event: response.output_text.delta\ndata: {\"delta\":\"seen\"}\n\n",
                "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
            ))
        } else {
            http_response(
                "200 OK",
                "application/json",
                r#"{"id":"image","model":"gpt-5.5","choices":[{"message":{"role":"assistant","content":"seen"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
            )
        };
        let server = spawn_server(state.clone(), vec![response]).await;
        let mut first = ConversationMessage::tool_result("one", "Read", "image attached", false);
        first.blocks.push(ContentBlock::Image {
            data: "cGl4ZWxz".into(),
            mime_type: "image/png".into(),
        });
        let history = vec![
            ConversationMessage::assistant(vec![
                ContentBlock::ToolUse {
                    id: "one".into(),
                    name: "Read".into(),
                    input: r#"{"path":"screen.png"}"#.into(),
                    thought_signature: None,
                },
                ContentBlock::ToolUse {
                    id: "two".into(),
                    name: "Read".into(),
                    input: r#"{"path":"fixture.txt"}"#.into(),
                    thought_signature: None,
                },
            ]),
            first,
            ConversationMessage::tool_result("two", "Read", "ordinary text", false),
        ];
        let request = MessageRequest {
            model: "gpt-5.5".into(),
            max_tokens: 64,
            messages: api::convert_messages(&history),
            ..Default::default()
        };
        let client = OpenAiCompatClient::new("test", OpenAiCompatConfig::openai())
            .with_base_url(server.base_url());
        let client = if responses {
            client.with_api_format(ApiFormat::OpenAiResponses)
        } else {
            client
        };
        client
            .send_message(&request, None)
            .await
            .expect("image follow-up request should succeed");
        let captures = state.lock().await;
        let body: serde_json::Value = serde_json::from_str(&captures[0].body).unwrap();
        if responses {
            let input = body["input"].as_array().unwrap();
            let outputs: Vec<_> = input
                .iter()
                .enumerate()
                .filter(|(_, v)| v["type"] == "function_call_output")
                .collect();
            assert_eq!(outputs.len(), 2);
            let image_index = input
                .iter()
                .position(|v| v.to_string().contains("data:image/png;base64,cGl4ZWxz"))
                .unwrap();
            assert!(outputs.iter().all(|(i, _)| *i < image_index));
        } else {
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages[1]["role"], "tool");
            assert_eq!(messages[2]["role"], "tool");
            assert_eq!(messages[3]["role"], "user");
            assert_eq!(
                messages[3]["content"][0]["image_url"]["url"],
                "data:image/png;base64,cGl4ZWxz"
            );
        }
    }
}

#[tokio::test]
async fn deepseek_tool_continuation_replays_unsigned_session_reasoning() {
    use runtime::{ApiRequest, ContentBlock, ConversationMessage, TextCompletionOptions};

    let captured = Arc::new(Mutex::new(Vec::new()));
    let server = spawn_server(captured.clone(), vec![http_response("200 OK", "application/json",
        r#"{"id":"done","model":"deepseek-flash","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#
    )]).await;
    let client = ProviderClient::OpenAi(
        OpenAiCompatClient::new("fixture", OpenAiCompatConfig::openai())
            .with_base_url(server.base_url()),
    );
    let request = ApiRequest {
        messages: vec![
            ConversationMessage::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "fixture reasoning".into(),
                    signature: None,
                },
                ContentBlock::ToolUse {
                    id: "call_one".into(),
                    name: "weather".into(),
                    input: r#"{"city":"test"}"#.into(),
                    thought_signature: None,
                },
            ]),
            ConversationMessage::tool_result("call_one", "weather", "clear", false),
        ],
        system_prompt: runtime::SystemPrompt::default(),
        trace_id: None,
        pre_compact_discovered_tools: std::collections::BTreeSet::new(),
    };
    // Keep tool contracts intact while projecting private documentation.
    // A data field named "description" is not schema documentation.
    let mut tools = sample_request(true).tools.unwrap();
    tools[0].description = Some("Weather by team@example.test".into());
    tools[0].input_schema["properties"]["city"]["description"] =
        json!("Located at /Users/ExamplePerson/notes.txt");
    tools[0].input_schema["properties"]["description"] =
        json!({"type":"string","enum":["contract@example.test"]});
    let continuation = client.session_message_request(
        "deepseek-flash",
        &request,
        TextCompletionOptions {
            max_tokens: 100,
            include_tools: true,
            cache_prefix: false,
            thinking_enabled: true,
        },
        Some(tools),
        api::SessionRequestFields::default(),
    );
    client.send_message(&continuation, None).await.unwrap();
    let requests = captured.lock().await;
    let payload: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(payload["tools"][0]["function"]["name"], "weather");
    let function = &payload["tools"][0]["function"];
    assert_eq!(function["description"], "Weather by [redacted-email]");
    let properties = &function["parameters"]["properties"];
    assert_eq!(
        properties["city"]["description"],
        "Located at [redacted-home]/notes.txt"
    );
    assert_eq!(
        properties["description"]["enum"][0],
        "contract@example.test"
    );
    let messages = &payload["messages"];
    assert_eq!(messages[0]["reasoning_content"], "fixture reasoning");
    assert_eq!(messages[0]["tool_calls"][0]["id"], "call_one");
    assert_eq!(messages[1]["tool_call_id"], "call_one");
}
