mod cache_observation;
mod client;
pub use cache_observation::{local_key as cache_route_key, CacheRequestObservation};
mod completion;
pub mod model_discovery;
pub use completion::{convert_messages, session_message_request};
mod error;
mod http_client;
mod http_transport;
mod nexus_transport;
pub use nexus_transport::ModelAccess;
mod prompt_cache;
mod providers;
mod recorded_response;
pub use recorded_response::{flush_response_captures, RecordedResponse};
mod request_scope;
mod sse;
mod stream_collect;
mod stream_diagnostics;
mod tool_privacy;
mod types;

pub use client::{
    base_url_for_mode, oauth_token_is_expired, read_base_url, read_xai_base_url,
    resolve_saved_oauth_token, resolve_startup_auth_source, with_projected_request, MessageStream,
    OAuthTokenSet, ProviderClient,
};
pub use error::{
    format_context_window_blocked_error, format_user_visible_api_error, ApiError, ErrorAction,
};
pub use http_client::{
    build_http_client, build_http_client_or_default, build_http_client_with,
    build_http_client_with_opts, ProxyConfig, TimeoutConfig,
};
pub use http_transport::{
    parse_retry_after, request_id_from_headers, HttpRequestResult, HttpTransport, RetryNotifier,
    RetryPolicy,
};
pub use prompt_cache::{
    cache_break_cause, cache_root, CacheBreakEvent, PromptCache, PromptCacheConfig,
    PromptCachePaths, PromptCacheRecord, PromptCacheRequestRow, PromptCacheStats, ResponseTraceIds,
};
pub use providers::anthropic::{
    is_anthropic_api_key, is_claude_code_oauth_token, is_proxy_auth_token, AnthropicClient,
    AnthropicClient as ApiClient, AuthSource, CacheTtl, DEFAULT_BASE_URL,
};
pub use providers::codex::{CodexClient, DEFAULT_CODEX_BASE_URL};
pub use providers::gemini::GeminiClient;
pub use providers::openai_compat::{
    build_chat_completion_request, flatten_tool_result_content, is_reasoning_model,
    model_rejects_is_error_field, model_requires_reasoning_content_in_history, translate_message,
    OpenAiCompatClient, OpenAiCompatConfig,
};
pub use providers::registry::{
    estimate_request_overhead_tokens, explain_model_not_served, max_tokens_for_model,
    max_tokens_for_model_from_config, max_tokens_for_model_with_override, model_token_limit,
    model_token_limit_from_config, preflight_message_request, proxy_account_for_model,
    resolve_model, resolve_model_alias_from_config, resolve_provider_from_config,
    select_proxy_account, AccountSource, ApiFormat, Credential, ModelConfigEntry,
    ModelProviderMapping, ModelTokenLimit, ProviderConnectionConfig, ResolvedProvider,
    SelectedAccount, SudoCodeConfig,
};
pub use providers::{detect_provider_kind, AuthMode, ProviderKind};
pub use sse::{parse_frame, SseParser};
pub use stream_collect::ResponseAccumulator;
pub use types::{
    CacheHints, ContentBlockDelta, ContentBlockDeltaEvent, ContentBlockStartEvent,
    ContentBlockStopEvent, ImageSource, InputContentBlock, InputMessage, MessageDelta,
    MessageDeltaEvent, MessageRequest, MessageResponse, MessageStartEvent, MessageStopEvent,
    OutputContentBlock, RequestMetadata, SessionRequestFields, StreamEvent, ToolChoice,
    ToolDefinition, ToolResultContentBlock, Usage,
};

pub use telemetry::{
    AnalyticsEvent, AnthropicRequestProfile, ClientIdentity, JsonlTelemetrySink,
    MemoryTelemetrySink, SessionTraceRecord, SessionTracer, TelemetryEvent, TelemetrySink,
    DEFAULT_ANTHROPIC_VERSION,
};

/// Crate-wide mutex for tests that mutate process-global environment
/// variables. All test modules in this crate that touch `SUDO_CODE_CONFIG_HOME`,
/// `ANTHROPIC_API_KEY`, etc. must acquire this lock to prevent flaky
/// failures from concurrent env var access.
#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
