use std::collections::HashMap;
use std::sync::Arc;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::Duration;

use api::{
    AnthropicClient, ApiClient, ApiError, ApiFormat, ContentBlockDelta, ContentBlockDeltaEvent,
    ContentBlockStartEvent, Credential, InputContentBlock, InputMessage, MessageDeltaEvent,
    MessageRequest, OutputContentBlock, PromptCache, PromptCacheConfig, ProviderClient,
    ProviderKind, ResolvedProvider, StreamEvent, ToolChoice, ToolDefinition,
};
use serde_json::json;
use telemetry::{ClientIdentity, MemoryTelemetrySink, SessionTracer, TelemetryEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[tokio::test]
async fn send_message_posts_json_and_parses_response() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let body = concat!(
        "{",
        "\"id\":\"msg_test\",",
        "\"type\":\"message\",",
        "\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"Hello from Claude\"}],",
        "\"model\":\"claude-3-7-sonnet-latest\",",
        "\"stop_reason\":\"end_turn\",",
        "\"stop_sequence\":null,",
        "\"usage\":{\"input_tokens\":12,\"output_tokens\":4},",
        "\"request_id\":\"req_body_123\"",
        "}"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;

    let client = ApiClient::new("test-key")
        .with_auth_token(Some("proxy-token".to_string()))
        .with_base_url(server.base_url());
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    assert_eq!(response.id, "msg_test");
    assert_eq!(response.total_tokens(), 16);
    assert_eq!(response.request_id.as_deref(), Some("req_body_123"));
    assert_eq!(response.usage.cache_creation_input_tokens, 0);
    assert_eq!(response.usage.cache_read_input_tokens, 0);
    assert_eq!(
        response.content,
        vec![OutputContentBlock::Text {
            text: "Hello from Claude".to_string(),
        }]
    );

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("test-key")
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer proxy-token")
    );
    assert_eq!(
        request.headers.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );
    assert_eq!(
        request.headers.get("user-agent").map(String::as_str),
        Some(concat!("sudocode/", env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(
        request.headers.get("anthropic-beta").map(String::as_str),
        Some("claude-code-20250219,prompt-caching-scope-2026-01-05,advanced-tool-use-2025-11-20")
    );
    let body: serde_json::Value =
        serde_json::from_str(&request.body).expect("request body should be json");
    assert_eq!(
        body.get("model").and_then(serde_json::Value::as_str),
        Some("claude-3-7-sonnet-latest")
    );
    assert!(body.get("stream").is_none());
    assert_eq!(body["tools"][0]["name"], json!("get_weather"));
    assert_eq!(body["tool_choice"]["type"], json!("auto"));
    assert!(
        body.get("betas").is_none(),
        "betas must travel via the anthropic-beta header, not the request body"
    );
}

#[tokio::test]
async fn send_message_blocks_oversized_requests_before_the_http_call() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", "{}")],
    )
    .await;

    let client = AnthropicClient::new("test-key").with_base_url(server.base_url());
    let error = client
        .send_message(
            &MessageRequest {
                model: "claude-sonnet-4-6".to_string(),
                max_tokens: 64_000,
                messages: vec![InputMessage {
                    role: "user".to_string(),
                    content: vec![InputContentBlock::Text {
                        text: "x".repeat(600_000),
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
async fn send_message_applies_request_profile_and_records_telemetry() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "application/json",
            concat!(
                "{",
                "\"id\":\"msg_profile\",",
                "\"type\":\"message\",",
                "\"role\":\"assistant\",",
                "\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],",
                "\"model\":\"claude-3-7-sonnet-latest\",",
                "\"stop_reason\":\"end_turn\",",
                "\"stop_sequence\":null,",
                "\"usage\":{\"input_tokens\":1,\"cache_creation_input_tokens\":2,\"cache_read_input_tokens\":3,\"output_tokens\":1}",
                "}"
            ),
            &[("request-id", "req_profile_123")],
        )],
    )
    .await;
    let sink = Arc::new(MemoryTelemetrySink::default());

    let client = AnthropicClient::new("test-key")
        .with_base_url(server.base_url())
        .with_client_identity(ClientIdentity::new("sudocode", "9.9.9").with_runtime("rust-cli"))
        .with_beta("tools-2026-04-01")
        .with_extra_body_param("metadata", json!({"source": "sudocode"}))
        .with_session_tracer(SessionTracer::new("session-telemetry", sink.clone()));

    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    assert_eq!(response.request_id.as_deref(), Some("req_profile_123"));

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(
        request.headers.get("anthropic-beta").map(String::as_str),
        Some("claude-code-20250219,prompt-caching-scope-2026-01-05,advanced-tool-use-2025-11-20,tools-2026-04-01")
    );
    assert_eq!(
        request.headers.get("user-agent").map(String::as_str),
        Some("sudocode/9.9.9")
    );
    let body: serde_json::Value =
        serde_json::from_str(&request.body).expect("request body should be json");
    assert_eq!(body["metadata"]["source"], json!("sudocode"));
    assert!(
        body.get("betas").is_none(),
        "betas must travel via the anthropic-beta header, not the request body"
    );

    let events = sink.events();
    // After optimization: no more duplicate SessionTrace records
    // Events: HttpRequestStarted, HttpRequestDebug, HttpResponseDebug, HttpRequestSucceeded, Analytics
    assert_eq!(events.len(), 5);
    assert!(matches!(
        &events[0],
        TelemetryEvent::HttpRequestStarted {
            session_id,
            request_id,
            attempt: 1,
            method,
            path,
            ..
        } if session_id == "session-telemetry" && request_id.starts_with("req_") && method == "POST" && path == "/v1/messages"
    ));
    assert!(matches!(
        &events[1],
        TelemetryEvent::HttpRequestDebug {
            request_id,
            method,
            url,
            ..
        } if request_id.starts_with("req_") && method == "POST" && url.contains("/v1/messages")
    ));
    assert!(matches!(
        &events[2],
        TelemetryEvent::HttpResponseDebug {
            session_id,
            request_id,
            status: 200,
            ..
        } if session_id == "session-telemetry" && request_id.starts_with("req_")
    ));
    assert!(matches!(
        &events[3],
        TelemetryEvent::HttpRequestSucceeded {
            request_id,
            provider_request_id,
            status: 200,
            ..
        } if request_id.starts_with("req_") && provider_request_id.as_deref() == Some("req_profile_123")
    ));
    assert!(matches!(
        &events[4],
        TelemetryEvent::Analytics(event)
            if event.namespace == "api"
                && event.action == "message_usage"
                && event.properties.get("total_tokens") == Some(&json!(7))
                && event.properties.get("estimated_cost_usd") == Some(&json!("$0.0001"))
    ));
}

#[tokio::test]
async fn send_message_parses_prompt_cache_token_usage_from_response() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let body = concat!(
        "{",
        "\"id\":\"msg_cache_tokens\",",
        "\"type\":\"message\",",
        "\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"Cache tokens\"}],",
        "\"model\":\"claude-3-7-sonnet-latest\",",
        "\"stop_reason\":\"end_turn\",",
        "\"stop_sequence\":null,",
        "\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":321,\"cache_read_input_tokens\":654,\"output_tokens\":4}",
        "}"
    );
    let server = spawn_server(
        state,
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;

    let client = AnthropicClient::new("test-key").with_base_url(server.base_url());
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("request should succeed");

    assert_eq!(response.usage.input_tokens, 12);
    assert_eq!(response.usage.cache_creation_input_tokens, 321);
    assert_eq!(response.usage.cache_read_input_tokens, 654);
    assert_eq!(response.usage.output_tokens, 4);
}

#[tokio::test]
async fn given_empty_usage_object_when_send_message_parses_response_then_usage_defaults_to_zero() {
    // given
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let body = concat!(
        "{",
        "\"id\":\"msg_empty_usage\",",
        "\"type\":\"message\",",
        "\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"Hello from Claude\"}],",
        "\"model\":\"claude-3-7-sonnet-latest\",",
        "\"stop_reason\":\"end_turn\",",
        "\"stop_sequence\":null,",
        "\"usage\":{}",
        "}"
    );
    let server = spawn_server(
        state,
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;
    let client = AnthropicClient::new("test-key").with_base_url(server.base_url());

    // when
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("response with empty usage object should still parse");

    // then
    assert_eq!(response.id, "msg_empty_usage");
    assert_eq!(response.total_tokens(), 0);
    assert_eq!(response.usage.input_tokens, 0);
    assert_eq!(response.usage.cache_creation_input_tokens, 0);
    assert_eq!(response.usage.cache_read_input_tokens, 0);
    assert_eq!(response.usage.output_tokens, 0);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn stream_message_parses_sse_events_with_tool_use() {
    let _guard = env_lock();
    let temp_root = std::env::temp_dir().join(format!(
        "api-stream-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::env::set_var("SUDO_CODE_CONFIG_HOME", &temp_root);
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stream\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":8,\"cache_creation_input_tokens\":13,\"cache_read_input_tokens\":21,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_123\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Paris\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":8,\"cache_creation_input_tokens\":34,\"cache_read_input_tokens\":55,\"output_tokens\":1}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
        "data: [DONE]\n\n"
    );
    let server = spawn_server(
        state.clone(),
        vec![http_response_with_headers(
            "200 OK",
            "text/event-stream",
            sse,
            &[("request-id", "req_stream_456")],
        )],
    )
    .await;

    let client = ApiClient::new("test-key")
        .with_auth_token(Some("proxy-token".to_string()))
        .with_base_url(server.base_url())
        .with_prompt_cache(PromptCache::new("stream-session"));
    let mut stream = client
        .stream_message(&sample_request(false), None)
        .await
        .expect("stream should start");

    assert_eq!(stream.request_id(), Some("req_stream_456"));

    let mut events = Vec::new();
    while let Some(event) = stream
        .next_event()
        .await
        .expect("stream event should parse")
    {
        events.push(event);
    }

    assert_eq!(events.len(), 6);
    assert!(matches!(events[0], StreamEvent::MessageStart(_)));
    assert!(matches!(
        events[1],
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            content_block: OutputContentBlock::ToolUse { .. },
            ..
        })
    ));
    assert!(matches!(
        events[2],
        StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
            delta: ContentBlockDelta::InputJsonDelta { .. },
            ..
        })
    ));
    assert!(matches!(events[3], StreamEvent::ContentBlockStop(_)));
    assert!(matches!(
        events[4],
        StreamEvent::MessageDelta(MessageDeltaEvent { .. })
    ));
    assert!(matches!(events[5], StreamEvent::MessageStop(_)));

    match &events[1] {
        StreamEvent::ContentBlockStart(ContentBlockStartEvent {
            content_block: OutputContentBlock::ToolUse { name, input, .. },
            ..
        }) => {
            assert_eq!(name, "get_weather");
            assert_eq!(input, &json!({}));
        }
        other => panic!("expected tool_use block, got {other:?}"),
    }

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert!(request.body.contains("\"stream\":true"));

    let cache_stats = client
        .prompt_cache_stats()
        .expect("prompt cache stats should exist");
    assert_eq!(cache_stats.tracked_requests, 1);
    assert_eq!(cache_stats.last_cache_creation_input_tokens, Some(34));
    assert_eq!(cache_stats.last_cache_read_input_tokens, Some(55));
    assert_eq!(
        cache_stats.last_cache_source.as_deref(),
        Some("api-response")
    );

    let _ = std::fs::remove_dir_all(temp_root);
    std::env::remove_var("SUDO_CODE_CONFIG_HOME");
}

/// Usage must be recorded even when `message_stop` lands in a later TCP frame.
///
/// A `message_delta` carrying a `stop_reason` ends the message logically, and
/// the stream stops reading the socket at that point — so a `message_stop` that
/// upstream sent in a separate frame is never parsed. Recording only on
/// `message_stop` therefore made accounting depend on where the gateway's frame
/// boundaries happened to fall. A live three-turn session against the pool
/// recorded exactly one of its three requests this way: turn 1 arrived
/// coalesced, turns 2 and 3 did not, and both the usage telemetry and the
/// prompt-cache ledger — the instrument cache breaks are diagnosed from — lost
/// two thirds of their rows without any error anywhere.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn usage_is_recorded_when_message_stop_arrives_in_a_later_frame() {
    let _guard = env_lock();
    let temp_root = std::env::temp_dir().join(format!(
        "api-stream-split-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::env::set_var("SUDO_CODE_CONFIG_HOME", &temp_root);
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let head = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_split\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":8,\"cache_creation_input_tokens\":13,\"cache_read_input_tokens\":21,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":8,\"cache_creation_input_tokens\":34,\"cache_read_input_tokens\":55,\"output_tokens\":1}}\n\n",
    );
    let tail = concat!(
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
        "data: [DONE]\n\n"
    );
    let server =
        spawn_split_body_server(state.clone(), "200 OK", "text/event-stream", head, tail).await;

    let client = ApiClient::new("test-key")
        .with_auth_token(Some("proxy-token".to_string()))
        .with_base_url(server.base_url())
        .with_prompt_cache(PromptCache::new("split-frame-session"));
    let mut stream = client
        .stream_message(&sample_request(true), None)
        .await
        .expect("stream should start");

    while let Some(_event) = stream
        .next_event()
        .await
        .expect("stream event should parse")
    {}

    let cache_stats = client
        .prompt_cache_stats()
        .expect("prompt cache stats should exist");
    assert_eq!(
        cache_stats.tracked_requests, 1,
        "the request went unrecorded because message_stop was in a second frame"
    );
    assert_eq!(cache_stats.last_cache_creation_input_tokens, Some(34));
    assert_eq!(cache_stats.last_cache_read_input_tokens, Some(55));

    let _ = std::fs::remove_dir_all(temp_root);
    std::env::remove_var("SUDO_CODE_CONFIG_HOME");
}

#[tokio::test]
async fn retries_retryable_failures_before_succeeding() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            http_response(
                "429 Too Many Requests",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
            ),
            http_response(
                "409 Conflict",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"conversation_in_progress\",\"message\":\"This conversation already has a turn in progress\"}}",
            ),
            http_response(
                "200 OK",
                "application/json",
                "{\"id\":\"msg_retry\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Recovered\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
            ),
        ],
    )
    .await;

    let client = ApiClient::new("test-key")
        .with_base_url(server.base_url())
        .with_retry_policy(2, Duration::from_millis(1), Duration::from_millis(2));

    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("retry should eventually succeed");

    assert_eq!(response.total_tokens(), 5);
    assert_eq!(state.lock().await.len(), 3);
}

#[tokio::test]
async fn anthropic_session_backend_conflict_stops_without_retrying() {
    for error_type in ["session_backend_conflict", "unknown_error"] {
        let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let body = json!({
            "type": "error", "error": {
                "type": error_type,
                "message": "This conversation is bound to a different account, key or backend."
            }
        })
        .to_string();
        let server = spawn_server(
            state.clone(),
            vec![http_response("409 Conflict", "application/json", &body)],
        )
        .await;
        let client = ApiClient::new("test-key")
            .with_base_url(server.base_url())
            .with_retry_policy(2, Duration::from_millis(1), Duration::from_millis(2));
        let err = client
            .send_message(&sample_request(false), None)
            .await
            .expect_err("an unchanged request cannot repair this conflict");
        assert!(matches!(
            err,
            ApiError::Api { ref error_type, retryable: false, .. }
                if error_type.as_deref() == Some("session_backend_conflict")
        ));
        assert_eq!(state.lock().await.len(), 1);
    }
}

#[tokio::test]
async fn honors_retry_after_header_on_rate_limit() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            http_response_with_headers(
                "429 Too Many Requests",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
                &[("retry-after", "1")],
            ),
            http_response(
                "200 OK",
                "application/json",
                "{\"id\":\"msg_retry_after\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Recovered\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
            ),
        ],
    )
    .await;

    // Tiny exponential backoff: without honoring Retry-After the retry would
    // fire near-instantly. The 1s Retry-After header must dominate the wait.
    let client = ApiClient::new("test-key")
        .with_base_url(server.base_url())
        .with_retry_policy(2, Duration::from_millis(1), Duration::from_secs(5));

    let started = std::time::Instant::now();
    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("retry should eventually succeed");
    let elapsed = started.elapsed();

    assert_eq!(response.total_tokens(), 5);
    assert_eq!(state.lock().await.len(), 2);
    assert!(
        elapsed >= Duration::from_secs(1),
        "Retry-After: 1 should delay the retry by at least 1s, waited {elapsed:?}"
    );
}

#[tokio::test]
async fn provider_client_dispatches_anthropic_requests() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            "{\"id\":\"msg_provider\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Dispatched\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
        )],
    )
    .await;

    let resolved = ResolvedProvider {
        kind: ProviderKind::Anthropic,
        api_format: ApiFormat::AnthropicMessages,
        base_url: server.base_url(),
        credential: Credential::ApiKey("test-key".to_string()),
        model_id: "claude-sonnet-4-6".to_string(),
        extra_body: serde_json::Map::new(),
        cache_ttl_1h: None,
    };
    let client = ProviderClient::from_resolved(&resolved, None)
        .expect("anthropic provider client should be constructed");

    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("provider-dispatched request should succeed");

    assert_eq!(response.total_tokens(), 5);

    let captured = state.lock().await;
    let request = captured.first().expect("server should capture request");
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("test-key")
    );
}

#[tokio::test]
async fn surfaces_retry_exhaustion_for_persistent_retryable_errors() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            http_response(
                "503 Service Unavailable",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}",
            ),
            http_response(
                "503 Service Unavailable",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"still busy\"}}",
            ),
        ],
    )
    .await;

    let client = ApiClient::new("test-key")
        .with_base_url(server.base_url())
        .with_retry_policy(1, Duration::from_millis(1), Duration::from_millis(2));

    let error = client
        .send_message(&sample_request(false), None)
        .await
        .expect_err("persistent 503 should fail");

    match error {
        ApiError::RetriesExhausted {
            attempts,
            last_error,
        } => {
            assert_eq!(attempts, 2);
            assert!(matches!(
                *last_error,
                ApiError::Api {
                    status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    retryable: true,
                    ..
                }
            ));
        }
        other => panic!("expected retries exhausted, got {other:?}"),
    }
}

#[tokio::test]
async fn retries_multiple_retryable_failures_with_exponential_backoff_and_jitter() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            http_response(
                "429 Too Many Requests",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
            ),
            http_response(
                "500 Internal Server Error",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"boom\"}}",
            ),
            http_response(
                "503 Service Unavailable",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}",
            ),
            http_response(
                "429 Too Many Requests",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down again\"}}",
            ),
            http_response(
                "503 Service Unavailable",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"still busy\"}}",
            ),
            http_response(
                "200 OK",
                "application/json",
                "{\"id\":\"msg_exp_retry\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Recovered after 5\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}",
            ),
        ],
    )
    .await;

    let client = ApiClient::new("test-key")
        .with_base_url(server.base_url())
        .with_retry_policy(8, Duration::from_millis(1), Duration::from_millis(4));
    let started_at = std::time::Instant::now();

    let response = client
        .send_message(&sample_request(false), None)
        .await
        .expect("8-retry policy should absorb 5 retryable failures");

    let elapsed = started_at.elapsed();
    assert_eq!(response.total_tokens(), 5);
    assert_eq!(
        state.lock().await.len(),
        6,
        "client should issue 1 original + 5 retry requests before the 200"
    );
    // Jittered sleeps are bounded by 2 * max_backoff per retry (base + jitter),
    // so 5 sleeps fit comfortably below this upper bound with generous slack.
    assert!(
        elapsed < Duration::from_secs(5),
        "retries should complete promptly, took {elapsed:?}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn send_message_reuses_recent_completion_cache_entries() {
    let _guard = env_lock();
    let temp_root = std::env::temp_dir().join(format!(
        "api-prompt-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::env::set_var("SUDO_CODE_CONFIG_HOME", &temp_root);

    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            "{\"id\":\"msg_cached\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Cached once\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":4000,\"output_tokens\":2}}",
        )],
    )
    .await;

    let client = AnthropicClient::new("test-key")
        .with_base_url(server.base_url())
        .with_prompt_cache(PromptCache::new("integration-session"));

    let first = client
        .send_message(&sample_request(false), None)
        .await
        .expect("first request should succeed");
    let second = client
        .send_message(&sample_request(false), None)
        .await
        .expect("second request should reuse cache");

    assert_eq!(first.content, second.content);
    assert_eq!(state.lock().await.len(), 1);

    let cache_stats = client
        .prompt_cache_stats()
        .expect("prompt cache stats should exist");
    assert_eq!(cache_stats.completion_cache_hits, 1);
    assert_eq!(cache_stats.completion_cache_misses, 1);
    assert_eq!(cache_stats.completion_cache_writes, 1);
    // A replay has no provider request, usage charge or prompt-cache refresh.
    assert_eq!(cache_stats.tracked_requests, 1);
    assert_eq!(cache_stats.input_tokens_observed_requests, 1);
    assert_eq!(cache_stats.total_input_tokens, 3);
    assert_eq!(cache_stats.total_cache_read_input_tokens, 4000);
    assert_eq!(cache_stats.total_cache_creation_input_tokens, 5);

    let _ = std::fs::remove_dir_all(temp_root);
    std::env::remove_var("SUDO_CODE_CONFIG_HOME");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn send_message_tracks_unexpected_prompt_cache_breaks() {
    let _guard = env_lock();
    let temp_root = std::env::temp_dir().join(format!(
        "api-prompt-break-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::env::set_var("SUDO_CODE_CONFIG_HOME", &temp_root);

    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state,
        vec![
            http_response(
                "200 OK",
                "application/json",
                "{\"id\":\"msg_one\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"One\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":6000,\"output_tokens\":2}}",
            ),
            http_response(
                "200 OK",
                "application/json",
                "{\"id\":\"msg_two\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Two\"}],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":1000,\"output_tokens\":2}}",
            ),
        ],
    )
    .await;

    let request = sample_request(false);
    let client = AnthropicClient::new("test-key")
        .with_base_url(server.base_url())
        .with_prompt_cache(PromptCache::with_config(PromptCacheConfig {
            session_id: "break-session".to_string(),
            completion_ttl: Duration::from_secs(0),
            ..PromptCacheConfig::default()
        }));

    client
        .send_message(&request, None)
        .await
        .expect("first response should succeed");
    client
        .send_message(&request, None)
        .await
        .expect("second response should succeed");

    let cache_stats = client
        .prompt_cache_stats()
        .expect("prompt cache stats should exist");
    assert_eq!(cache_stats.unexpected_cache_breaks, 1);
    assert_eq!(
        cache_stats.last_break_reason.as_deref(),
        Some("cache read tokens dropped while prompt fingerprint remained stable")
    );

    let _ = std::fs::remove_dir_all(temp_root);
    std::env::remove_var("SUDO_CODE_CONFIG_HOME");
}

/// One whole response, transported as a stream. Every caller that used to send
/// a conversation-sized request non-streaming now goes through this, so the
/// wire shape is the thing worth pinning: `stream: true` regardless of what the
/// caller's request said, and the same `MessageResponse` back.
#[tokio::test]
async fn send_message_streamed_streams_the_request_and_returns_one_response() {
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_collected\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":8,\"cache_creation_input_tokens\":13,\"cache_read_input_tokens\":21,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Summary.\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "text/event-stream", sse)],
    )
    .await;

    let client =
        ProviderClient::Anthropic(ApiClient::new("test-key").with_base_url(server.base_url()));
    // The caller's request says `stream: false` — the transport decision is
    // not the caller's to make.
    let response = client
        .send_message_streamed(&sample_request(false), None)
        .await
        .expect("a streamed request should collect into one response");

    assert_eq!(
        response.content,
        vec![OutputContentBlock::Text {
            text: "Summary.".to_string(),
        }]
    );
    assert_eq!(response.stop_reason.as_deref(), Some("end_turn"));
    // The prompt-cache numbers only ever arrive on `message_start`; losing
    // them would make every collected turn look like a cache miss.
    assert_eq!(response.usage.cache_read_input_tokens, 21);
    assert_eq!(response.usage.cache_creation_input_tokens, 13);
    assert_eq!(response.usage.output_tokens, 4);

    let requests = state.lock().await;
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value =
        serde_json::from_str(&requests[0].body).expect("body should be json");
    assert_eq!(body["stream"], json!(true));
}

/// An upstream that ignores `stream: true` and answers with the whole message
/// body. The answer is complete and paid for: read it. Re-sending the
/// conversation to get a reply we already have is what this used to do.
#[tokio::test]
async fn a_json_body_answered_to_a_streaming_request_is_read_not_re_sent() {
    let body = concat!(
        "{\"id\":\"msg_unframed\",\"type\":\"message\",\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"Unframed but complete.\"}],",
        "\"model\":\"claude-3-7-sonnet-latest\",\"stop_reason\":\"end_turn\",",
        "\"usage\":{\"input_tokens\":30,\"cache_read_input_tokens\":4000,\"output_tokens\":6}}"
    );
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    // One queued response: a second request would find the server gone, which
    // is the assertion — the body we already have is enough.
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "application/json", body)],
    )
    .await;

    let client =
        ProviderClient::Anthropic(ApiClient::new("test-key").with_base_url(server.base_url()));
    let response = client
        .send_message_streamed(&sample_request(false), None)
        .await
        .expect("a complete body is a complete answer, whatever framing it used");

    assert_eq!(
        response.content,
        vec![OutputContentBlock::Text {
            text: "Unframed but complete.".to_string(),
        }]
    );
    assert_eq!(response.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(response.usage.cache_read_input_tokens, 4000);
    assert_eq!(captured_paths(&state).await, vec!["/v1/messages"]);
}

/// The exact-count preflight uploads the whole conversation a second time —
/// the `count_tokens` body *is* the message body. A turn using a fraction of
/// its window cannot be pushed over the line by estimator error, so buying the
/// exact number there is a round trip that cannot change the outcome. It used
/// to happen on every single turn.
#[tokio::test]
async fn preflight_does_not_count_tokens_when_the_request_is_far_from_the_window() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            &ok_message_body(),
        )],
    )
    .await;

    let client = ApiClient::new("test-key").with_base_url(server.base_url());
    client
        .send_message(&small_known_model_request(), None)
        .await
        .expect("request should succeed");

    assert_eq!(captured_paths(&state).await, vec!["/v1/messages"]);
}

/// Near the line the exact number does change the verdict, so it is still
/// worth the upload — and it still rejects the request before it is sent.
#[tokio::test]
async fn preflight_counts_tokens_when_an_exact_answer_could_change_the_verdict() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![http_response(
            "200 OK",
            "application/json",
            "{\"input_tokens\":190000}",
        )],
    )
    .await;

    let client = ApiClient::new("test-key").with_base_url(server.base_url());
    let error = client
        .send_message(&near_window_request(), None)
        .await
        .expect_err("190K counted plus a 32K reservation is over the 200K window");

    assert!(
        matches!(
            error,
            ApiError::ContextWindowExceeded {
                estimated_input_tokens: 190_000,
                requested_output_tokens: 32_000,
                context_window_tokens: 200_000,
                ..
            }
        ),
        "expected the exact count to drive the rejection, got {error:?}"
    );
    assert_eq!(
        captured_paths(&state).await,
        vec!["/v1/messages/count_tokens"],
        "the message itself must never be sent once the count rules it out"
    );
}

/// `api.sudorouter.ai` answers `/v1/messages/count_tokens` with 404. A gateway
/// that does not implement the endpoint will not start mid-session, so asking
/// again every turn is the same wasted upload with an answer we already have.
#[tokio::test]
async fn a_gateway_without_count_tokens_is_asked_once_and_then_left_alone() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            http_response(
                "404 Not Found",
                "application/json",
                "{\"type\":\"error\",\"error\":{\"type\":\"not_found_error\",\"message\":\"not_found\"}}",
            ),
            http_response("200 OK", "application/json", &ok_message_body()),
            http_response("200 OK", "application/json", &ok_message_body()),
        ],
    )
    .await;

    let client = ApiClient::new("test-key").with_base_url(server.base_url());
    let request = near_window_request();
    client
        .send_message(&request, None)
        .await
        .expect("a missing count endpoint must fall back to the local estimate, not fail the turn");
    client
        .send_message(&request, None)
        .await
        .expect("second turn should succeed");

    assert_eq!(
        captured_paths(&state).await,
        vec!["/v1/messages/count_tokens", "/v1/messages", "/v1/messages"],
    );
}

/// The latch has to stay narrow: a rate limit or a 5xx says this attempt
/// failed, not that the endpoint is absent. Disabling the check on those would
/// silently drop the context-window guard for the rest of the session.
#[tokio::test]
async fn a_transient_count_tokens_failure_does_not_disable_the_check() {
    let rate_limited = http_response(
        "429 Too Many Requests",
        "application/json",
        "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}",
    );
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let server = spawn_server(
        state.clone(),
        vec![
            rate_limited.clone(),
            http_response("200 OK", "application/json", &ok_message_body()),
            rate_limited,
            http_response("200 OK", "application/json", &ok_message_body()),
        ],
    )
    .await;

    let client = ApiClient::new("test-key").with_base_url(server.base_url());
    let request = near_window_request();
    for turn in 0..2 {
        client
            .send_message(&request, None)
            .await
            .unwrap_or_else(|error| panic!("turn {turn} should fall back and succeed: {error:?}"));
    }

    assert_eq!(
        captured_paths(&state).await,
        vec![
            "/v1/messages/count_tokens",
            "/v1/messages",
            "/v1/messages/count_tokens",
            "/v1/messages",
        ],
    );
}

#[tokio::test]
#[ignore = "requires ANTHROPIC_API_KEY and network access"]
async fn live_stream_smoke_test() {
    let client = ApiClient::from_env().expect("ANTHROPIC_API_KEY must be set");
    let mut stream = client
        .stream_message(
            &MessageRequest {
                model: std::env::var("ANTHROPIC_MODEL")
                    .unwrap_or_else(|_| "claude-3-7-sonnet-latest".to_string()),
                max_tokens: 32,
                messages: vec![InputMessage::user_text(
                    "Reply with exactly: hello from rust",
                )],
                system: None,
                tools: None,
                tool_choice: None,
                stream: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("live stream should start");

    while let Some(_event) = stream
        .next_event()
        .await
        .expect("live stream should yield events")
    {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedRequest {
    method: String,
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
    let address = listener
        .local_addr()
        .expect("listener should have local addr");
    let join_handle = tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.expect("server should accept");
            let captured = capture_request(&mut socket).await;
            state.lock().await.push(captured);

            socket
                .write_all(response.as_bytes())
                .await
                .expect("response write should succeed");
        }
    });

    TestServer {
        base_url: format!("http://{address}"),
        join_handle,
    }
}

/// Serves one response whose body is written in two pieces, with a gap between
/// them, so the client reads `head` and `tail` as separate chunks.
///
/// A single `write_all` of a small body arrives coalesced, which is the one
/// framing under which nothing goes wrong — so no single-write server can catch
/// a defect that only appears when a frame boundary falls in the wrong place.
async fn spawn_split_body_server(
    state: Arc<Mutex<Vec<CapturedRequest>>>,
    status: &'static str,
    content_type: &'static str,
    head: &'static str,
    tail: &'static str,
) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let address = listener
        .local_addr()
        .expect("listener should have local addr");
    let join_handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("server should accept");
        let captured = capture_request(&mut socket).await;
        state.lock().await.push(captured);

        let headers = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            head.len() + tail.len()
        );
        socket
            .write_all(headers.as_bytes())
            .await
            .expect("header write should succeed");
        socket
            .write_all(head.as_bytes())
            .await
            .expect("head write should succeed");
        socket.flush().await.expect("head flush should succeed");
        tokio::time::sleep(Duration::from_millis(50)).await;
        socket
            .write_all(tail.as_bytes())
            .await
            .expect("tail write should succeed");
        socket.flush().await.expect("tail flush should succeed");
    });

    TestServer {
        base_url: format!("http://{address}"),
        join_handle,
    }
}

async fn capture_request(socket: &mut tokio::net::TcpStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let mut header_end = None;

    loop {
        let mut chunk = [0_u8; 1024];
        let read = socket
            .read(&mut chunk)
            .await
            .expect("request read should succeed");
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            header_end = Some(position);
            break;
        }
    }

    let header_end = header_end.expect("request should include headers");
    let (header_bytes, remaining) = buffer.split_at(header_end);
    let header_text = String::from_utf8(header_bytes.to_vec()).expect("headers should be utf8");
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().expect("request line should exist");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method should exist").to_string();
    let path = parts.next().expect("path should exist").to_string();
    let mut headers = HashMap::new();
    let mut content_length = 0_usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').expect("header should have colon");
        let value = value.trim().to_string();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().expect("content length should parse");
        }
        if name.eq_ignore_ascii_case("x-session-id") {
            assert!(
                !headers.contains_key("x-session-id"),
                "duplicate session header"
            );
        }
        headers.insert(name.to_ascii_lowercase(), value);
    }

    let mut body = remaining[4..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0_u8; content_length - body.len()];
        let read = socket
            .read(&mut chunk)
            .await
            .expect("body read should succeed");
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }

    CapturedRequest {
        method,
        path,
        headers,
        body: String::from_utf8(body).expect("body should be utf8"),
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
        write!(&mut extra_headers, "{name}: {value}\r\n").expect("header write should succeed");
    }
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn gateway_session_header_stays_on_the_inference_origin() {
    let ok = http_response("200 OK", "application/json", &ok_message_body());
    let redirected = Arc::new(Mutex::new(Vec::new()));
    let destination = spawn_server(redirected.clone(), vec![ok.clone()]).await;
    let redirect = http_response_with_headers(
        "307 Temporary Redirect",
        "text/plain",
        "",
        &[("Location", &destination.base_url())],
    );
    let state = Arc::new(Mutex::new(Vec::new()));
    let gateway = spawn_server(
        state.clone(),
        vec![
            http_response("200 OK", "application/json", r#"{"input_tokens":150000}"#),
            http_response_with_headers(
                "307 Temporary Redirect",
                "text/plain",
                "",
                &[("Location", "/internal/messages")],
            ),
            redirect.clone(),
            redirect,
            ok.clone(),
            ok,
        ],
    )
    .await;

    let client = AnthropicClient::new("test-key")
        .with_base_url(gateway.base_url())
        .with_extra_body_param("metadata", json!({"user_id": "configured"}));
    let mut request = near_window_request();
    request.metadata = Some(api::RequestMetadata::for_session("session-redirect"));
    client
        .send_message(&request, None)
        .await
        .expect_err("a request with a session header must not follow a cross-origin redirect");

    for session in [None, Some("short"), Some("session/invalid")] {
        let request = MessageRequest {
            metadata: session.map(api::RequestMetadata::for_session),
            ..small_known_model_request()
        };
        client.send_message(&request, None).await.unwrap();
    }

    let sent = state.lock().await;
    let expected = [
        ("/v1/messages/count_tokens", None),
        ("/v1/messages", Some("session-redirect")),
        ("/internal/messages", Some("session-redirect")),
        ("/v1/messages", None),
        ("/v1/messages", None),
        ("/v1/messages", None),
    ];
    assert_eq!(sent.len(), expected.len());
    for (request, (path, id)) in sent.iter().zip(expected) {
        assert_eq!(request.path, path);
        assert_eq!(request.headers.get("x-session-id").map(String::as_str), id);
    }
    let body: serde_json::Value = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(body["metadata"], json!({"user_id": "configured"}));
    assert_eq!(sent[1].body, sent[2].body);
    assert_eq!(
        sent[1].headers["x-request-id"],
        sent[2].headers["x-request-id"]
    );

    let received = redirected.lock().await;
    assert_eq!(
        received.len(),
        1,
        "only the untagged request follows the cross-origin 307"
    );
    assert!(!received[0].headers.contains_key("x-session-id"));
    assert_eq!(
        received[0].headers["x-request-id"],
        sent[3].headers["x-request-id"]
    );
}

#[tokio::test]
async fn gateway_session_header_is_sent_by_both_openai_formats() {
    let chat = json!({
        "id": "chat",
        "model": "gpt-5.5",
        "choices": [{"message": {"role":"assistant", "content":"ok"}, "finish_reason":"stop"}],
        "usage": {"prompt_tokens":1, "completion_tokens":1},
    });
    let responses = concat!(
        "event: response.created\ndata: {\"id\":\"response\",\"model\":\"gpt-5.5\"}\n\n",
        "event: response.content_part.added\ndata: {}\n\n",
        "event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\n",
        "event: response.output_text.done\ndata: {}\n\n",
        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    );
    let state = Arc::new(Mutex::new(Vec::new()));
    let gateway = spawn_server(
        state.clone(),
        vec![
            http_response("200 OK", "application/json", &chat.to_string()),
            http_response("200 OK", "text/event-stream", responses),
        ],
    )
    .await;
    let openai = api::OpenAiCompatClient::new("test-key", api::OpenAiCompatConfig::openai())
        .with_base_url(format!("{}/v1", gateway.base_url()));
    for (format, id) in [
        (ApiFormat::OpenAiCompletions, "session-chat"),
        (ApiFormat::OpenAiResponses, "session-responses"),
    ] {
        let request = MessageRequest {
            model: "gpt-5.5".into(),
            messages: vec![InputMessage::user_text("Hello")],
            max_tokens: 16,
            metadata: Some(api::RequestMetadata::for_session(id)),
            ..Default::default()
        };
        openai
            .clone()
            .with_api_format(format)
            .send_message(&request, None)
            .await
            .unwrap();
    }

    let sent = state.lock().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].path, "/v1/chat/completions");
    assert_eq!(sent[0].headers["x-session-id"], "session-chat");
    assert_eq!(sent[1].path, "/v1/responses");
    assert_eq!(sent[1].headers["x-session-id"], "session-responses");
}

/// The routing key must survive onto the wire on BOTH transports.
///
/// `MessageRequest::metadata` is `#[serde(skip)]` — the Anthropic client
/// injects it — so a regression here produces a body with no `metadata` key
/// and no error anywhere. That is exactly how this shipped missing: an
/// upstream that pools Anthropic accounts routes on `metadata.user_id`, and
/// without it each turn of one conversation can land on a different account.
/// The prompt cache is per-account, so every hop is a cold prefix. Measured
/// through such an upstream: 33% reuse, against 67-73% everywhere else.
#[tokio::test]
async fn request_metadata_user_id_reaches_the_wire_on_both_transports() {
    for stream in [false, true] {
        let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let server = spawn_server(
            state.clone(),
            vec![http_response(
                "200 OK",
                "application/json",
                concat!(
                    "{",
                    "\"id\":\"msg_meta\",",
                    "\"type\":\"message\",",
                    "\"role\":\"assistant\",",
                    "\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],",
                    "\"model\":\"claude-3-7-sonnet-latest\",",
                    "\"stop_reason\":\"end_turn\",",
                    "\"stop_sequence\":null,",
                    "\"usage\":{\"input_tokens\":1,\"output_tokens\":1}",
                    "}"
                ),
            )],
        )
        .await;

        let client = AnthropicClient::new("test-key").with_base_url(server.base_url());
        let request = MessageRequest {
            metadata: Some(api::RequestMetadata::for_session("session-abc")),
            ..sample_request(stream)
        };
        if stream {
            let _ = client.stream_message(&request, None).await;
        } else {
            let _ = client.send_message(&request, None).await;
        }

        let captured = state.lock().await;
        let sent = captured.first().expect("server should capture request");
        assert_eq!(
            sent.headers["x-session-id"], "session-abc",
            "stream={stream}"
        );
        let body: serde_json::Value =
            serde_json::from_str(&sent.body).expect("request body should be json");
        let user_id = body["metadata"]["user_id"]
            .as_str()
            .expect("metadata.user_id must be a string on the wire");
        let decoded: serde_json::Value =
            serde_json::from_str(user_id).expect("user_id carries a JSON object");
        assert_eq!(
            decoded["session_id"], "session-abc",
            "stream={stream}: the routing key must be the conversation's session id",
        );
    }
}

#[tokio::test]
async fn anthropic_cache_scope_respects_tools_and_preserves_signed_history() {
    for with_tools in [false, true] {
        let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let server = spawn_server(
            state.clone(),
            vec![http_response(
                "200 OK",
                "application/json",
                &ok_message_body(),
            )],
        )
        .await;
        let client = AnthropicClient::new("fixture-key")
            .with_base_url(server.base_url())
            .with_cache_ttl_1h(true);
        let mut request = sample_request(false);
        request.model = KNOWN_WINDOW_MODEL.into();
        if !with_tools {
            request.tools = None;
            request.tool_choice = None;
        }
        request.cache_hints = Some(api::CacheHints {
            system_static: Some("shared static instructions".into()),
            system_dynamic: Some("fixture session context".into()),
            breakpoint_last_message: true,
        });
        request.messages.insert(
            0,
            InputMessage {
                role: "assistant".into(),
                content: vec![InputContentBlock::Thinking {
                    thinking: "preserved thinking".into(),
                    signature: Some("preserved-signature".into()),
                }],
            },
        );
        client
            .send_message(&request, None)
            .await
            .expect("cache request");
        let captured = state.lock().await;
        let body: serde_json::Value = serde_json::from_str(&captured[0].body).expect("wire JSON");
        let cache = &body["system"][0]["cache_control"];
        assert_eq!(cache["type"], "ephemeral");
        assert_eq!(cache["ttl"], "1h");
        if with_tools {
            assert!(
                cache.get("scope").is_none(),
                "ordinary tools precede system text"
            );
            assert_eq!(body["tools"][0]["name"], "get_weather");
        } else {
            assert_eq!(cache["scope"], "global");
        }
        assert_eq!(body["system"][1]["cache_control"]["ttl"], "1h");
        assert_eq!(
            body["messages"][1]["content"][1]["cache_control"]["ttl"],
            "1h"
        );
        assert_eq!(
            body["messages"][0]["content"][0]["thinking"],
            "preserved thinking"
        );
        assert_eq!(
            body["messages"][0]["content"][0]["signature"],
            "preserved-signature"
        );
    }
}

#[tokio::test]
async fn gemini_preserves_nullable_enum_on_the_http_wire() {
    let state = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let event = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let server = spawn_server(
        state.clone(),
        vec![http_response("200 OK", "text/event-stream", event)],
    )
    .await;
    let client = api::GeminiClient::from_resolved(&ResolvedProvider {
        kind: ProviderKind::Gemini,
        api_format: ApiFormat::GeminiGenerateContent,
        base_url: server.base_url(),
        credential: Credential::ApiKey("fixture-key".into()),
        model_id: "gemini-test".into(),
        extra_body: serde_json::Map::default(),
        cache_ttl_1h: Some(false),
    })
    .expect("Gemini client");
    let mut input = sample_request(false);
    input.model = "gemini-test".into();
    input.tools.as_mut().expect("sample tools")[0].input_schema["properties"]["units"] = json!({"type": ["string", "null"], "enum": ["celsius", "fahrenheit", null], "default": null});
    client
        .send_message(&input, None)
        .await
        .expect("Gemini reply");
    let captured = state.lock().await;
    let body: serde_json::Value =
        serde_json::from_str(&captured[0].body).expect("Gemini wire JSON");
    let schema = &body["tools"][0]["functionDeclarations"][0]["parameters"];
    assert_eq!(schema["required"], json!(["city"]));
    let units = &schema["properties"]["units"];
    assert_eq!(units["type"], "string");
    assert_eq!(units["nullable"], true);
    assert_eq!(units["enum"], json!(["celsius", "fahrenheit"]));
    assert!(units.get("default").is_none());
}

fn sample_request(stream: bool) -> MessageRequest {
    MessageRequest {
        model: "claude-3-7-sonnet-latest".to_string(),
        max_tokens: 64,
        messages: vec![InputMessage {
            role: "user".to_string(),
            content: vec![
                InputContentBlock::Text {
                    text: "Say hello".to_string(),
                },
                InputContentBlock::ToolResult {
                    tool_use_id: "toolu_prev".to_string(),
                    content: vec![api::ToolResultContentBlock::Json {
                        value: json!({"forecast": "sunny"}),
                    }],
                    is_error: false,
                },
            ],
        }],
        system: Some("Use tools when needed".to_string()),
        tools: Some(vec![ToolDefinition {
            name: "get_weather".to_string(),
            description: Some("Fetches the weather".to_string()),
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

/// A model the bundled capabilities table knows: 200K context window, 64K max
/// output. The preflight returns immediately for a model with no registered
/// limits, so an unknown model would let these tests pass without ever
/// reaching the decision they are about.
const KNOWN_WINDOW_MODEL: &str = "claude-sonnet-4-6";

/// Same conversation as [`sample_request`], pointed at a model whose window is
/// known — and using a negligible slice of it.
fn small_known_model_request() -> MessageRequest {
    MessageRequest {
        model: KNOWN_WINDOW_MODEL.to_string(),
        ..sample_request(false)
    }
}

/// A request whose local byte estimate lands past 80% of the 200K window:
/// ~150K tokens of message text (the estimate is serialized-bytes / 4) plus a
/// 32K output reservation, so ~182K of 200K. The local guard still passes it,
/// but it is close enough that estimator error could flip the verdict — which
/// is exactly when an exact remote count earns its round trip.
fn near_window_request() -> MessageRequest {
    MessageRequest {
        model: KNOWN_WINDOW_MODEL.to_string(),
        max_tokens: 32_000,
        messages: vec![InputMessage {
            role: "user".to_string(),
            content: vec![InputContentBlock::Text {
                text: "x".repeat(600_000),
            }],
        }],
        ..sample_request(false)
    }
}

fn ok_message_body() -> String {
    json!({
        "id": "msg_preflight",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "ok"}],
        "model": KNOWN_WINDOW_MODEL,
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 5, "output_tokens": 2},
    })
    .to_string()
}

/// Request paths in arrival order — what the client actually spent round trips
/// on, which is the whole subject of the preflight tests.
async fn captured_paths(state: &Arc<Mutex<Vec<CapturedRequest>>>) -> Vec<String> {
    state
        .lock()
        .await
        .iter()
        .map(|request| request.path.clone())
        .collect()
}
