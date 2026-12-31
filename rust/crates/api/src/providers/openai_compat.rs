use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::{ApiError, ProviderErrorBody, ProviderErrorEnvelope};
use crate::http_transport::{
    parse_retry_after, request_id_from_headers, HttpRequestResult, HttpTransport, RetryPolicy,
};
use crate::stream_collect::ResponseAccumulator;
use crate::stream_diagnostics::StreamProgress;
use crate::types::{
    is_reserved_request_body_key, ContentBlockDelta, ContentBlockDeltaEvent,
    ContentBlockStartEvent, ContentBlockStopEvent, InputContentBlock, InputMessage, MessageDelta,
    MessageDeltaEvent, MessageRequest, MessageResponse, MessageStartEvent, MessageStopEvent,
    OutputContentBlock, StreamEvent, ToolChoice, ToolDefinition, ToolResultContentBlock, Usage,
};

use super::inline_reasoning::InlineReasoning;
use super::registry::{preflight_message_request, ApiFormat};
use super::{Provider, ProviderFuture};

pub const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_DASHSCOPE_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiCompatConfig {
    pub provider_name: &'static str,
    pub api_key_env: &'static str,
    pub base_url_env: &'static str,
    pub default_base_url: &'static str,
    /// Maximum request body size in bytes. Provider-specific limits:
    /// - `DashScope`: 6MB (`6_291_456` bytes) - observed in dogfood testing
    /// - `OpenAI`: 100MB (`104_857_600` bytes)
    /// - `xAI`: 50MB (`52_428_800` bytes)
    pub max_request_body_bytes: usize,
}

const XAI_ENV_VARS: &[&str] = &["XAI_API_KEY"];
const OPENAI_ENV_VARS: &[&str] = &["OPENAI_API_KEY"];
const DASHSCOPE_ENV_VARS: &[&str] = &["DASHSCOPE_API_KEY"];

// Provider-specific request body size limits in bytes
const XAI_MAX_REQUEST_BODY_BYTES: usize = 52_428_800; // 50MB
const OPENAI_MAX_REQUEST_BODY_BYTES: usize = 104_857_600; // 100MB
const DASHSCOPE_MAX_REQUEST_BODY_BYTES: usize = 6_291_456; // 6MB (observed limit in dogfood)

impl OpenAiCompatConfig {
    #[must_use]
    pub const fn xai() -> Self {
        Self {
            provider_name: "xAI",
            api_key_env: "XAI_API_KEY",
            base_url_env: "XAI_BASE_URL",
            default_base_url: DEFAULT_XAI_BASE_URL,
            max_request_body_bytes: XAI_MAX_REQUEST_BODY_BYTES,
        }
    }

    #[must_use]
    pub const fn openai() -> Self {
        Self {
            provider_name: "OpenAI",
            api_key_env: "OPENAI_API_KEY",
            base_url_env: "OPENAI_BASE_URL",
            default_base_url: DEFAULT_OPENAI_BASE_URL,
            max_request_body_bytes: OPENAI_MAX_REQUEST_BODY_BYTES,
        }
    }

    /// Alibaba `DashScope` compatible-mode endpoint (Qwen family models).
    /// Uses the OpenAI-compatible REST shape at /compatible-mode/v1.
    /// Requested via Discord #sudocode-get-help: native Alibaba API for
    /// higher rate limits than going through `OpenRouter`.
    #[must_use]
    pub const fn dashscope() -> Self {
        Self {
            provider_name: "DashScope",
            api_key_env: "DASHSCOPE_API_KEY",
            base_url_env: "DASHSCOPE_BASE_URL",
            default_base_url: DEFAULT_DASHSCOPE_BASE_URL,
            max_request_body_bytes: DASHSCOPE_MAX_REQUEST_BODY_BYTES,
        }
    }

    #[must_use]
    pub fn credential_env_vars(self) -> &'static [&'static str] {
        match self.provider_name {
            "xAI" => XAI_ENV_VARS,
            "OpenAI" => OPENAI_ENV_VARS,
            "DashScope" => DASHSCOPE_ENV_VARS,
            _ => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub struct OpenAiCompatClient {
    http: HttpTransport,
    api_key: String,
    config: OpenAiCompatConfig,
    base_url: String,
    api_format: ApiFormat,
    retry_policy: RetryPolicy,
    /// Per-model extra request-body fields (`models.<alias>.extraBody`).
    extra_body: Map<String, Value>,
}

impl OpenAiCompatClient {
    pub(crate) fn replays_unsigned_reasoning(&self, model: &str) -> bool {
        self.api_format == ApiFormat::OpenAiCompletions
            && model_requires_reasoning_content_in_history(model)
    }

    const fn config(&self) -> OpenAiCompatConfig {
        self.config
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
    #[must_use]
    pub fn new(api_key: impl Into<String>, config: OpenAiCompatConfig) -> Self {
        Self {
            http: HttpTransport::new(),
            api_key: api_key.into(),
            config,
            base_url: read_base_url(config),
            api_format: ApiFormat::OpenAiCompletions,
            retry_policy: RetryPolicy::DEFAULT,
            extra_body: Map::new(),
        }
    }

    pub fn from_env(config: OpenAiCompatConfig) -> Result<Self, ApiError> {
        let Some(api_key) = read_env_non_empty(config.api_key_env)? else {
            return Err(ApiError::missing_credentials(
                config.provider_name,
                config.credential_env_vars(),
            ));
        };
        Ok(Self::new(api_key, config))
    }

    #[must_use]
    pub fn with_api_format(mut self, api_format: ApiFormat) -> Self {
        self.api_format = api_format;
        self
    }

    pub(crate) fn set_nexus_transport(
        &mut self,
        transport: crate::nexus_transport::NexusTransport,
    ) {
        self.http.set_nexus_transport(transport);
    }

    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Attach per-model extra request-body fields (`models.<alias>.extraBody`).
    ///
    /// The fields are merged into every outbound payload built by this client.
    /// The merge is additive: see [`merge_extra_body`] for the precedence rule.
    #[must_use]
    pub fn with_extra_body(mut self, extra_body: Map<String, Value>) -> Self {
        self.extra_body = extra_body;
        self
    }

    #[must_use]
    pub fn with_session_tracer(mut self, session_tracer: telemetry::SessionTracer) -> Self {
        self.http.set_session_tracer(session_tracer);
        self
    }

    #[must_use]
    pub fn session_tracer(&self) -> Option<&telemetry::SessionTracer> {
        self.http.session_tracer()
    }

    pub fn set_retry_notifier(
        &mut self,
        notifier: Option<std::sync::Arc<dyn crate::http_transport::RetryNotifier>>,
    ) {
        self.http.set_retry_notifier(notifier);
    }

    #[must_use]
    pub fn with_retry_policy(
        mut self,
        max_retries: u32,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        self.retry_policy = RetryPolicy {
            max_retries,
            initial_backoff,
            max_backoff,
        };
        self
    }

    pub async fn send_message(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<MessageResponse, ApiError> {
        let request = MessageRequest {
            stream: false,
            ..request.clone()
        };
        preflight_message_request(&request)?;
        if self.api_format == ApiFormat::OpenAiResponses {
            let mut stream = self
                .stream_message(
                    &MessageRequest {
                        stream: true,
                        ..request.clone()
                    },
                    trace_id,
                )
                .await?;
            return collect_response_stream(&mut stream, &request).await;
        }
        let result = self.send_request(&request, trace_id).await?;
        let client_request_id = result.request_id;
        let response = result.response;
        let request_id = request_id_from_headers(response.headers());
        let body = response.text().await.map_err(ApiError::from)?;
        // Some backends return {"error":{"message":"...","type":"...","code":...}}
        // instead of a valid completion object. Check for this before attempting
        // full deserialization so the user sees the actual error, not a cryptic
        // "missing field 'id'" parse failure.
        if let Ok(raw) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(err_obj) = raw.get("error") {
                let msg = err_obj
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("provider returned an error")
                    .to_string();
                let code = err_obj
                    .get("code")
                    .and_then(serde_json::Value::as_u64)
                    .map(|c| c as u16);
                return Err(ApiError::Api {
                    status: reqwest::StatusCode::from_u16(code.unwrap_or(400))
                        .unwrap_or(reqwest::StatusCode::BAD_REQUEST),
                    error_type: ProviderErrorBody::kind_from_json(err_obj),
                    message: Some(msg),
                    request_id,
                    body,
                    retryable: false,
                    suggested_action: suggested_action_for_status(
                        reqwest::StatusCode::from_u16(code.unwrap_or(400))
                            .unwrap_or(reqwest::StatusCode::BAD_REQUEST),
                    ),
                    retry_after: None,
                });
            }
        }
        let payload = serde_json::from_str::<ChatCompletionResponse>(&body).map_err(|error| {
            ApiError::json_deserialize(self.config.provider_name, &request.model, &body, error)
        })?;
        let has_usage = payload.usage.is_some();
        let mut normalized = normalize_response(&request.model, payload)?;
        if normalized.request_id.is_none() {
            normalized.request_id = request_id;
        }
        if has_usage {
            if let Some(tracer) = self.session_tracer() {
                tracer.record_usage_snapshot(
                    client_request_id,
                    telemetry::UsageTokens {
                        input_tokens: normalized.usage.input_tokens,
                        output_tokens: normalized.usage.output_tokens,
                        cache_creation_input_tokens: normalized.usage.cache_creation_input_tokens,
                        cache_read_input_tokens: normalized.usage.cache_read_input_tokens,
                        reported_total_tokens: normalized.usage.reported_total_tokens,
                    },
                    telemetry::UsageCost {
                        units: normalized.usage.cost_units,
                        currency: normalized.usage.cost_currency.as_deref(),
                    },
                );
            }
        }
        Ok(normalized)
    }

    pub async fn stream_message(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<MessageStream, ApiError> {
        preflight_message_request(request)?;
        let result = self
            .send_request(&request.clone().with_streaming(), trace_id)
            .await?;
        let response = result.response;
        Ok(match self.api_format {
            ApiFormat::OpenAiCompletions => MessageStream::chat(
                request_id_from_headers(response.headers()),
                result.request_id,
                response,
                self.config.provider_name,
                request.model.clone(),
                self.session_tracer().cloned(),
            ),
            ApiFormat::OpenAiResponses => MessageStream::responses(
                request_id_from_headers(response.headers()),
                result.request_id,
                response,
                request.model.clone(),
                self.session_tracer().cloned(),
            ),
            _ => unreachable!("OpenAiCompatClient only supports OpenAI-compatible formats"),
        })
    }

    /// Build URL, headers, body and send through `HttpTransport` with retries.
    async fn send_request(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<HttpRequestResult, ApiError> {
        match self.api_format {
            ApiFormat::OpenAiCompletions => check_request_body_size(request, self.config())?,
            ApiFormat::OpenAiResponses => {
                let estimated_bytes =
                    estimate_request_body_size_for_format(request, self.config(), self.api_format);
                let max_bytes = self.config().max_request_body_bytes;
                if estimated_bytes > max_bytes {
                    return Err(ApiError::RequestBodySizeExceeded {
                        estimated_bytes,
                        max_bytes,
                        provider: self.config().provider_name,
                    });
                }
            }
            _ => unreachable!("OpenAiCompatClient only supports OpenAI-compatible formats"),
        }

        let url = endpoint_for_format(&self.base_url, self.api_format);
        let mut body = match self.api_format {
            ApiFormat::OpenAiCompletions => build_chat_completion_request(request, self.config()),
            ApiFormat::OpenAiResponses => build_responses_request(request),
            _ => unreachable!("OpenAiCompatClient only supports OpenAI-compatible formats"),
        };
        merge_extra_body(&mut body, &self.extra_body);
        super::anthropic::dump_request_body(
            self.session_tracer(),
            if self.api_format == ApiFormat::OpenAiResponses {
                "responses"
            } else {
                "chat-completions"
            },
            &body,
        );

        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                "authorization".to_string(),
                format!("Bearer {}", self.api_key),
            ),
        ];
        self.http.add_session_header(&mut headers, request);

        self.http
            .send_json(
                &url,
                &headers,
                &body,
                &self.retry_policy,
                expect_success,
                trace_id,
            )
            .await
    }
}

/// Deserialize a JSON field as a `Vec<T>`, treating an explicit `null` value
/// the same as a missing field (i.e. as an empty vector).
/// Some OpenAI-compatible providers emit `"tool_calls": null` instead of
/// omitting the field or using `[]`, which serde's `#[serde(default)]` alone
/// does not tolerate — `default` only handles absent keys, not null values.
fn deserialize_null_as_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

impl Provider for OpenAiCompatClient {
    type Stream = MessageStream;

    fn send_message<'a>(
        &'a self,
        request: &'a MessageRequest,
        trace_id: Option<&'a str>,
    ) -> ProviderFuture<'a, MessageResponse> {
        Box::pin(async move { self.send_message(request, trace_id).await })
    }

    fn stream_message<'a>(
        &'a self,
        request: &'a MessageRequest,
        trace_id: Option<&'a str>,
    ) -> ProviderFuture<'a, Self::Stream> {
        Box::pin(async move { self.stream_message(request, trace_id).await })
    }
}

#[derive(Debug)]
pub struct MessageStream {
    request_id: Option<String>,
    client_request_id: String,
    response: crate::RecordedResponse,
    parser: MessageStreamParser,
    pending: VecDeque<StreamEvent>,
    done: bool,
    usage_recorded: bool,
    session_tracer: Option<telemetry::SessionTracer>,
    state: MessageStreamState,
    progress: StreamProgress,
}

impl MessageStream {
    fn chat(
        request_id: Option<String>,
        client_request_id: String,
        response: crate::RecordedResponse,
        provider: impl Into<String>,
        model: String,
        session_tracer: Option<telemetry::SessionTracer>,
    ) -> Self {
        let progress = StreamProgress::new(
            session_tracer.clone(),
            Some(client_request_id.clone()),
            model.clone(),
        );
        Self {
            request_id,
            client_request_id,
            response,
            parser: MessageStreamParser::Chat(OpenAiSseParser::with_context(
                provider,
                model.clone(),
            )),
            pending: VecDeque::new(),
            done: false,
            usage_recorded: false,
            session_tracer,
            state: MessageStreamState::Chat(ChatStreamState::new(model)),
            progress,
        }
    }

    fn responses(
        request_id: Option<String>,
        client_request_id: String,
        response: crate::RecordedResponse,
        model: String,
        session_tracer: Option<telemetry::SessionTracer>,
    ) -> Self {
        let progress = StreamProgress::new(
            session_tracer.clone(),
            Some(client_request_id.clone()),
            model.clone(),
        );
        Self {
            request_id,
            client_request_id,
            response,
            parser: MessageStreamParser::Responses(ResponsesSseParser::new()),
            pending: VecDeque::new(),
            done: false,
            usage_recorded: false,
            session_tracer,
            state: MessageStreamState::Responses(ResponsesStreamState::new(model)),
            progress,
        }
    }

    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    pub async fn next_event(&mut self) -> Result<Option<StreamEvent>, ApiError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                self.progress.observe_event(&event);
                return Ok(Some(event));
            }

            if self.done {
                // Ordinary chat may synthesize MessageStop at EOF. A managed
                // turn uses it to settle a dispatch, so every part of the
                // provider's terminal sequence must precede that event.
                if let (MessageStreamParser::Chat(parser), MessageStreamState::Chat(state)) =
                    (&self.parser, &self.state)
                {
                    if state.managed
                        && (!parser.done || state.stop_reason.is_none() || state.usage.is_none())
                    {
                        return Err(ApiError::incomplete_stream(
                            "OpenAI-compatible",
                            &state.model,
                            "managed stream requires finish_reason, usage and [DONE]",
                        ));
                    }
                }
                self.pending.extend(self.state.finish()?);
                self.record_usage_once();
                if let Some(event) = self.pending.pop_front() {
                    self.progress.observe_event(&event);
                    return Ok(Some(event));
                }
                return Ok(None);
            }

            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    self.progress.observe_chunk(chunk.len());
                    match (&mut self.parser, &mut self.state) {
                        (MessageStreamParser::Chat(parser), MessageStreamState::Chat(state)) => {
                            for parsed in parser.push(&chunk)? {
                                self.progress.sse_events_read += 1;
                                self.pending.extend(state.ingest_chunk(parsed)?);
                            }
                            // [DONE] terminates SSE independently of HTTP EOF.
                            // The preceding usage-only chunk must be consumed
                            // before the final normalized events are emitted.
                            self.done = parser.done;
                        }
                        (
                            MessageStreamParser::Responses(parser),
                            MessageStreamState::Responses(state),
                        ) => {
                            for frame in parser.push(&chunk) {
                                self.progress.sse_events_read += 1;
                                self.pending.extend(state.ingest_frame(&frame)?);
                            }
                            self.done = state.stop_reason.is_some();
                        }
                        _ => unreachable!("message stream parser/state mismatch"),
                    }
                    let pending = match &self.parser {
                        MessageStreamParser::Chat(parser) => &parser.buffer,
                        MessageStreamParser::Responses(parser) => &parser.buffer,
                    };
                    self.progress.parsed_chunk(pending);
                }
                Ok(None) => {
                    // Flush any trailing non-SSE body (HTML error page, bare
                    // JSON error) so it surfaces instead of being dropped.
                    if let (MessageStreamParser::Chat(parser), MessageStreamState::Chat(state)) =
                        (&mut self.parser, &mut self.state)
                    {
                        for parsed in parser.finish()? {
                            self.progress.sse_events_read += 1;
                            self.pending.extend(state.ingest_chunk(parsed)?);
                        }
                    }
                    self.done = true;
                }
                Err(error) => {
                    if let Some(tracer) = &self.session_tracer {
                        let error_chain = format_error_chain(&error);
                        tracer.record_stream_error(telemetry::StreamErrorTelemetry {
                            request_id: self.client_request_id.clone(),
                            model: self.state.model().to_string(),
                            chunks_read: self.progress.chunks_read,
                            sse_events_read: self.progress.sse_events_read,
                            usage_seen: self.state.usage().is_some(),
                            stream_finished: self.state.is_finished(),
                            error_message: error.to_string(),
                            error_chain,
                        });
                    }
                    return Err(ApiError::from(error));
                }
            }
        }
    }

    fn record_usage_once(&mut self) {
        if let Some(usage) = self.state.usage() {
            runtime::compaction_scope::record_usage(usage.token_usage());
        }

        if self.usage_recorded {
            return;
        }
        self.usage_recorded = true;
        let Some(usage) = self.state.usage() else {
            return;
        };
        runtime::compaction_scope::record_usage(usage.token_usage());
        let Some(tracer) = &self.session_tracer else {
            return;
        };
        tracer.record_usage_snapshot(
            self.client_request_id.clone(),
            telemetry::UsageTokens {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_creation_input_tokens: usage.cache_creation_input_tokens,
                cache_read_input_tokens: usage.cache_read_input_tokens,
                reported_total_tokens: usage.reported_total_tokens,
            },
            telemetry::UsageCost {
                units: usage.cost_units,
                currency: usage.cost_currency.as_deref(),
            },
        );
    }
}

#[derive(Debug)]
enum MessageStreamParser {
    Chat(OpenAiSseParser),
    Responses(ResponsesSseParser),
}

#[derive(Debug)]
enum MessageStreamState {
    Chat(ChatStreamState),
    Responses(ResponsesStreamState),
}

impl MessageStreamState {
    fn finish(&mut self) -> Result<Vec<StreamEvent>, ApiError> {
        let terminal = match self {
            Self::Chat(state) => state.stop_reason.is_some(),
            Self::Responses(state) => state.stop_reason.is_some(),
        };
        if runtime::compaction_scope::is_active() && !terminal {
            return Err(ApiError::incomplete_stream(
                "OpenAI-compatible",
                self.model(),
                "summary stream ended without a provider terminal event",
            ));
        }
        match self {
            Self::Chat(state) => state.finish(),
            Self::Responses(state) => Ok(state.finish()),
        }
    }

    fn usage(&self) -> Option<&Usage> {
        match self {
            Self::Chat(state) => state.usage.as_ref(),
            Self::Responses(state) => state.usage.as_ref(),
        }
    }

    fn model(&self) -> &str {
        match self {
            Self::Chat(state) => &state.model,
            Self::Responses(state) => &state.model,
        }
    }

    const fn is_finished(&self) -> bool {
        match self {
            Self::Chat(state) => state.finished,
            Self::Responses(state) => state.finished,
        }
    }
}

#[derive(Debug, Default)]
struct OpenAiSseParser {
    buffer: Vec<u8>,
    provider: String,
    model: String,
    done: bool,
}

impl OpenAiSseParser {
    fn with_context(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            buffer: Vec::new(),
            provider: provider.into(),
            model: model.into(),
            done: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<Vec<ChatCompletionChunk>, ApiError> {
        self.buffer.extend_from_slice(chunk);
        if crate::sse::body_opens_as_json(&self.buffer) {
            // Not an SSE stream at all — a gateway that ignored `stream: true`
            // and is answering with one JSON object. Frame splitting must not
            // run over it: a blank line anywhere inside a pretty-printed body
            // would be read as a frame terminator and cut the object in half.
            // Hold everything for `finish`, which knows how to read a whole
            // body.
            return Ok(Vec::new());
        }
        let mut events = Vec::new();

        while let Some(frame) = next_sse_frame(&mut self.buffer) {
            let event = match parse_sse_frame(&frame, &self.provider, &self.model)? {
                ChatSseFrame::Chunk(event) => event,
                ChatSseFrame::Done => {
                    self.done = true;
                    self.buffer.clear();
                    break;
                }
                ChatSseFrame::Ignored => continue,
            };
            if let Some(usage) = &event.usage {
                runtime::compaction_scope::record_usage(usage.to_api_usage().token_usage());
            }
            if event
                .choices
                .iter()
                .any(|choice| choice.finish_reason.is_some())
            {
                runtime::compaction_scope::record_completed_response()
                    .map_err(|error| ApiError::Configuration(error.to_string()))?;
            }
            events.push(event);
        }

        Ok(events)
    }

    /// Flush whatever is left in the buffer once the HTTP stream ends. A
    /// well-formed SSE stream ends on a frame separator, so leftovers are
    /// either a whole non-streaming completion from a gateway that ignored
    /// `stream: true`, or a non-SSE body (HTML error page, bare JSON error)
    /// that never contained a separator — read the first, surface the second,
    /// drop neither.
    fn finish(&mut self) -> Result<Vec<ChatCompletionChunk>, ApiError> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        let trailing = std::mem::take(&mut self.buffer);
        let tail = String::from_utf8_lossy(&trailing);
        if let Some(chunk) = whole_completion_as_chunk(&tail) {
            return Ok(vec![chunk]);
        }
        // A leftover frame at end-of-stream that fails to parse is a
        // truncation, not a malformed model payload: surface it as a retryable
        // IncompleteStream instead of a JSON error that blames the model.
        match parse_sse_frame(&tail, &self.provider, &self.model) {
            Ok(ChatSseFrame::Chunk(event)) => Ok(vec![event]),
            Ok(ChatSseFrame::Done) => {
                self.done = true;
                Ok(Vec::new())
            }
            // An unframed body that does not parse as JSON at all was cut off
            // mid-object. Nothing else sees these bytes — `push` holds whole
            // bodies for this method — so returning empty would drop a
            // truncation silently and report a successful empty turn.
            Ok(ChatSseFrame::Ignored) if crate::sse::unframed_body_was_truncated(tail.trim()) => {
                Err(ApiError::incomplete_stream(
                    &self.provider,
                    &self.model,
                    &tail,
                ))
            }
            Ok(ChatSseFrame::Ignored) => Ok(Vec::new()),
            // An error envelope is a real answer about a real problem — keep it
            // rather than marking it a retryable truncation and re-uploading the
            // conversation to be told the same thing. Reachable for any JSON
            // body now that `push` holds those back for this method.
            Err(error @ ApiError::Api { .. }) => Err(error),
            Err(_) => Err(ApiError::incomplete_stream(
                &self.provider,
                &self.model,
                &tail,
            )),
        }
    }
}

/// Re-shape a whole non-streaming chat completion into the single chunk the
/// stream would have carried, for a gateway that ignored `stream: true` and
/// answered with the entire object.
///
/// The answer is already generated and already paid for. Dropping it — which is
/// what happened before, since the body matches no SSE frame — reported an empty
/// response to the caller, whose only recourse was to re-send the whole
/// conversation: a second upload and a second generation, both billed.
///
/// Going back through `ChatCompletionChunk` rather than straight to a
/// `MessageResponse` means the ordinary streaming state machine does the
/// translation, so content, reasoning, tool calls, the stop reason and usage all
/// take exactly the path they take for a real stream.
fn whole_completion_as_chunk(body: &str) -> Option<ChatCompletionChunk> {
    let raw = serde_json::from_str::<serde_json::Value>(body).ok()?;
    // Discriminate on the one shape only a non-streaming completion has: a
    // `message` on the choice, where a chunk carries a `delta`. `object` would
    // be the documented discriminator, but plenty of OpenAI-compatible gateways
    // omit it, and an over-permissive match here would turn some unrelated JSON
    // object into a successful empty turn.
    raw.pointer("/choices/0/message")?;
    let response = serde_json::from_str::<ChatCompletionResponse>(body).ok()?;
    let choice = response.choices.into_iter().next()?;
    Some(ChatCompletionChunk {
        id: response.id,
        model: Some(response.model),
        choices: vec![ChunkChoice {
            delta: ChunkDelta {
                content: choice.message.content,
                reasoning: choice.message.reasoning,
                reasoning_content: choice.message.reasoning_content,
                tool_calls: choice
                    .message
                    .tool_calls
                    .into_iter()
                    .enumerate()
                    .map(|(index, call)| DeltaToolCall {
                        index: u32::try_from(index).unwrap_or(u32::MAX),
                        id: Some(call.id),
                        function: DeltaFunction {
                            name: Some(call.function.name),
                            arguments: Some(call.function.arguments),
                        },
                    })
                    .collect(),
            },
            finish_reason: choice.finish_reason,
        }],
        usage: response.usage,
    })
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
struct ChatStreamState {
    managed: bool,
    model: String,
    message_id: Option<String>,
    response_model: Option<String>,
    message_started: bool,
    text_started: bool,
    text_finished: bool,
    finished: bool,
    stop_reason: Option<String>,
    usage: Option<Usage>,
    tool_calls: BTreeMap<u32, ToolCallState>,
    thinking_started: bool,
    thinking_finished: bool,
    inline_reasoning: Option<InlineReasoning>,
}

impl ChatStreamState {
    fn new(model: String) -> Self {
        Self {
            managed: runtime::managed_dispatch::enabled(),
            inline_reasoning: InlineReasoning::for_model(&model),
            model,
            message_id: None,
            response_model: None,
            message_started: false,
            text_started: false,
            text_finished: false,
            finished: false,
            stop_reason: None,
            usage: None,
            tool_calls: BTreeMap::new(),
            thinking_started: false,
            thinking_finished: false,
        }
    }

    fn check_managed_chunk(&self, chunk: &ChatCompletionChunk) -> Result<(), ApiError> {
        let reason = chunk
            .choices
            .first()
            .and_then(|c| c.finish_reason.as_deref());
        if self.usage.is_some()
            || chunk.choices.len() > 1
            || (self.stop_reason.is_some() && !chunk.choices.is_empty())
            || (chunk.usage.is_some() && self.stop_reason.is_none() && reason.is_none())
            || reason.is_some_and(|v| {
                !matches!(
                    v,
                    "stop" | "length" | "tool_calls" | "content_filter" | "function_call"
                )
            })
        {
            return Err(ApiError::incomplete_stream(
                "OpenAI-compatible",
                &self.model,
                "invalid managed stream terminal sequence",
            ));
        }
        Ok(())
    }

    fn ingest_chunk(&mut self, chunk: ChatCompletionChunk) -> Result<Vec<StreamEvent>, ApiError> {
        if self.managed {
            self.check_managed_chunk(&chunk)?;
        }
        let mut events = Vec::new();
        if self.message_id.is_none() && !chunk.id.is_empty() {
            self.message_id = Some(chunk.id.clone());
        }
        if self.response_model.is_none() {
            self.response_model = chunk.model.filter(|model| !model.is_empty());
        }

        if let Some(usage) = chunk.usage {
            self.usage
                .get_or_insert_with(Usage::default)
                .merge_snapshot(usage.to_api_usage());
        }

        for choice in chunk.choices {
            if let Some(reasoning) =
                normalize_reasoning(choice.delta.reasoning, choice.delta.reasoning_content)
            {
                if !reasoning.is_empty() {
                    // Native structured reasoning already establishes the
                    // protocol. Its answer may contain literal <think> text.
                    self.inline_reasoning = None;
                }
                self.ingest_thinking(reasoning, &mut events);
            }

            if let Some(content) = choice.delta.content.filter(|value| !value.is_empty()) {
                let segments = if let Some(parser) = &mut self.inline_reasoning {
                    parser.push(&content)
                } else {
                    vec![(false, content)]
                };
                self.ingest_content(segments, &mut events);
            }

            for tool_call in choice.delta.tool_calls {
                self.close_thinking(&mut events);
                let tool_index_offset = self.tool_index_offset();
                let (start_event, delta_event, stop_event) = {
                    let state = self.tool_calls.entry(tool_call.index).or_default();
                    state.apply(tool_call);
                    let block_index = state.block_index(tool_index_offset);
                    let start_event = if state.started {
                        None
                    } else if let Some(event) = state.start_event(tool_index_offset)? {
                        state.started = true;
                        Some(event)
                    } else {
                        continue;
                    };
                    let delta_event = state.delta_event(tool_index_offset);
                    let stop_event = if choice.finish_reason.as_deref() == Some("tool_calls")
                        && !state.stopped
                    {
                        state.stopped = true;
                        Some(ContentBlockStopEvent { index: block_index })
                    } else {
                        None
                    };
                    (start_event, delta_event, stop_event)
                };
                if let Some(start_event) = start_event {
                    self.ensure_message_started(&mut events);
                    events.push(StreamEvent::ContentBlockStart(start_event));
                }
                if let Some(delta_event) = delta_event {
                    events.push(StreamEvent::ContentBlockDelta(delta_event));
                }
                if let Some(stop_event) = stop_event {
                    events.push(StreamEvent::ContentBlockStop(stop_event));
                }
            }

            if let Some(finish_reason) = choice.finish_reason {
                if finish_reason == "content_filter" {
                    self.ensure_message_started(&mut events);
                }
                self.stop_reason = Some(normalize_finish_reason(&finish_reason));
                if finish_reason == "tool_calls" {
                    let tool_index_offset = self.tool_index_offset();
                    for state in self.tool_calls.values_mut() {
                        if state.started && !state.stopped {
                            state.stopped = true;
                            events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                                index: state.block_index(tool_index_offset),
                            }));
                        }
                    }
                }
            }
        }

        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<StreamEvent>, ApiError> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;

        let mut events = Vec::new();
        if let Some(parser) = &mut self.inline_reasoning {
            let segments = parser.finish()?;
            self.ingest_content(segments, &mut events);
        }
        self.close_thinking(&mut events);
        if self.text_started && !self.text_finished {
            self.text_finished = true;
            events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                index: self.text_block_index(),
            }));
        }

        let tool_index_offset = self.tool_index_offset();
        let mut tool_events = Vec::new();
        for state in self.tool_calls.values_mut() {
            if !state.started {
                if let Some(start_event) = state.start_event(tool_index_offset)? {
                    state.started = true;
                    tool_events.push(StreamEvent::ContentBlockStart(start_event));
                    if let Some(delta_event) = state.delta_event(tool_index_offset) {
                        tool_events.push(StreamEvent::ContentBlockDelta(delta_event));
                    }
                }
            }
            if state.started && !state.stopped {
                state.stopped = true;
                tool_events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                    index: state.block_index(tool_index_offset),
                }));
            }
        }
        if !tool_events.is_empty() {
            self.ensure_message_started(&mut events);
            events.extend(tool_events);
        }

        if self.message_started {
            events.push(StreamEvent::MessageDelta(MessageDeltaEvent {
                delta: MessageDelta {
                    stop_reason: Some(
                        self.stop_reason
                            .clone()
                            .unwrap_or_else(|| "end_turn".to_string()),
                    ),
                    stop_sequence: None,
                },
                usage: self.usage.clone().unwrap_or_default(),
            }));
            events.push(StreamEvent::MessageStop(MessageStopEvent {}));
        }
        Ok(events)
    }

    fn ingest_content(&mut self, segments: Vec<(bool, String)>, events: &mut Vec<StreamEvent>) {
        for (reasoning, text) in segments {
            if reasoning {
                self.ingest_thinking(text, events);
            } else {
                self.close_thinking(events);
                if !self.text_started {
                    self.ensure_message_started(events);
                    self.text_started = true;
                    events.push(StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                        index: self.text_block_index(),
                        content_block: OutputContentBlock::Text {
                            text: String::new(),
                        },
                    }));
                }
                events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                    index: self.text_block_index(),
                    delta: ContentBlockDelta::TextDelta { text },
                }));
            }
        }
    }

    fn ingest_thinking(&mut self, thinking: String, events: &mut Vec<StreamEvent>) {
        if !self.thinking_started {
            self.ensure_message_started(events);
            self.thinking_started = true;
            events.push(StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 0,
                content_block: OutputContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                },
            }));
        }
        if !thinking.is_empty() {
            events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 0,
                delta: ContentBlockDelta::ThinkingDelta { thinking },
            }));
        }
    }

    fn ensure_message_started(&mut self, events: &mut Vec<StreamEvent>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        events.push(StreamEvent::MessageStart(MessageStartEvent {
            message: MessageResponse {
                id: self.message_id.clone().unwrap_or_default(),
                kind: "message".to_string(),
                role: "assistant".to_string(),
                content: Vec::new(),
                model: self
                    .response_model
                    .clone()
                    .unwrap_or_else(|| self.model.clone()),
                stop_reason: None,
                stop_sequence: None,
                usage: Usage::default(),
                request_id: None,
                gateway_request_id: None,
            },
        }));
    }

    fn close_thinking(&mut self, events: &mut Vec<StreamEvent>) {
        if self.thinking_started && !self.thinking_finished {
            self.thinking_finished = true;
            events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                index: 0,
            }));
        }
    }

    const fn text_block_index(&self) -> u32 {
        if self.thinking_started {
            1
        } else {
            0
        }
    }

    const fn tool_index_offset(&self) -> u32 {
        if self.thinking_started {
            2
        } else {
            1
        }
    }
}

#[derive(Debug, Default)]
struct ToolCallState {
    openai_index: u32,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    emitted_len: usize,
    started: bool,
    stopped: bool,
}

impl ToolCallState {
    fn apply(&mut self, tool_call: DeltaToolCall) {
        self.openai_index = tool_call.index;
        if let Some(id) = tool_call.id {
            self.id = Some(id);
        }
        if let Some(name) = tool_call.function.name {
            self.name = Some(name);
        }
        if let Some(arguments) = tool_call.function.arguments {
            self.arguments.push_str(&arguments);
        }
    }

    const fn block_index(&self, offset: u32) -> u32 {
        self.openai_index + offset
    }

    #[allow(clippy::unnecessary_wraps)]
    fn start_event(&self, offset: u32) -> Result<Option<ContentBlockStartEvent>, ApiError> {
        let Some(name) = self.name.clone() else {
            return Ok(None);
        };
        let id = self
            .id
            .clone()
            .unwrap_or_else(|| format!("tool_call_{}", self.openai_index));
        Ok(Some(ContentBlockStartEvent {
            index: self.block_index(offset),
            content_block: OutputContentBlock::ToolUse {
                id,
                name,
                input: json!({}),
                thought_signature: None,
            },
        }))
    }

    fn delta_event(&mut self, offset: u32) -> Option<ContentBlockDeltaEvent> {
        if self.emitted_len >= self.arguments.len() {
            return None;
        }
        let delta = self.arguments[self.emitted_len..].to_string();
        self.emitted_len = self.arguments.len();
        Some(ContentBlockDeltaEvent {
            index: self.block_index(offset),
            delta: ContentBlockDelta::InputJsonDelta {
                partial_json: delta,
            },
        })
    }
}

#[derive(Debug, Default)]
struct ResponsesSseParser {
    buffer: Vec<u8>,
}

impl ResponsesSseParser {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<ResponsesSseFrame> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();

        while let Some(frame) = self.next_frame() {
            frames.push(frame);
        }

        frames
    }

    fn next_frame(&mut self) -> Option<ResponsesSseFrame> {
        let text = std::str::from_utf8(&self.buffer).ok()?;
        let (frame_end, sep_len) = if let Some(pos) = text.find("\n\n") {
            (pos, 2)
        } else {
            let pos = text.find("\r\n\r\n")?;
            (pos, 4)
        };

        let frame_text = &text[..frame_end];
        let mut event_type = String::new();
        let mut data_lines: Vec<String> = Vec::new();

        for line in frame_text.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event_type = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                data_lines.push(value.trim().to_string());
            }
        }

        self.buffer.drain(..frame_end + sep_len);

        let data = data_lines.join("\n");
        if event_type.is_empty() && data.is_empty() {
            return None;
        }

        Some(ResponsesSseFrame { event_type, data })
    }
}

#[derive(Debug)]
struct ResponsesSseFrame {
    event_type: String,
    data: String,
}

#[derive(Debug)]
struct ResponsesStreamState {
    model: String,
    message_started: bool,
    finished: bool,
    thinking_block: Option<ResponseThinkingBlockState>,
    text_block_started: bool,
    text_block_index: u32,
    tool_blocks: BTreeMap<u32, ResponseToolBlockState>,
    next_block_index: u32,
    usage: Option<Usage>,
    stop_reason: Option<String>,
}

/// A reasoning block exists only after its start event has been emitted.
#[derive(Debug)]
struct ResponseThinkingBlockState {
    index: u32,
    is_closed: bool,
    has_delta: bool,
}

#[derive(Debug)]
struct ResponseToolBlockState {
    block_index: u32,
    started: bool,
    stopped: bool,
}

impl ResponsesStreamState {
    fn new(model: String) -> Self {
        Self {
            model,
            message_started: false,
            finished: false,
            thinking_block: None,
            text_block_started: false,
            text_block_index: 0,
            tool_blocks: BTreeMap::new(),
            next_block_index: 0,
            usage: None,
            stop_reason: None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn ingest_frame(&mut self, frame: &ResponsesSseFrame) -> Result<Vec<StreamEvent>, ApiError> {
        if frame.data.is_empty() || frame.data == "[DONE]" {
            return Ok(Vec::new());
        }

        let json: Value = serde_json::from_str(&frame.data)
            .map_err(|e| ApiError::json_deserialize("OpenAI", &self.model, &frame.data, e))?;

        let mut events = Vec::new();

        match frame.event_type.as_str() {
            "response.created" => {
                if !self.message_started {
                    self.message_started = true;
                    let id = json_str(&json, "id");
                    let model = json
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or(&self.model);
                    events.push(StreamEvent::MessageStart(MessageStartEvent {
                        message: MessageResponse {
                            id: id.to_string(),
                            kind: "message".to_string(),
                            role: "assistant".to_string(),
                            content: Vec::new(),
                            model: model.to_string(),
                            stop_reason: None,
                            stop_sequence: None,
                            usage: Usage::default(),
                            request_id: None,
                            gateway_request_id: None,
                        },
                    }));
                }
            }
            "response.content_part.added" => {
                self.close_thinking_block(&mut events);
                self.ensure_text_block(&mut events);
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = json_str(&json, "delta");
                if !delta.is_empty() {
                    let thinking = self.ensure_thinking_block(&mut events);
                    thinking.has_delta = true;
                    events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                        index: thinking.index,
                        delta: ContentBlockDelta::ThinkingDelta {
                            thinking: delta.to_string(),
                        },
                    }));
                }
            }
            "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
                self.close_thinking_block(&mut events);
            }
            "response.output_text.delta" => {
                let delta = json_str(&json, "delta");
                if !delta.is_empty() {
                    self.close_thinking_block(&mut events);
                    self.ensure_text_block(&mut events);
                    events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                        index: self.text_block_index,
                        delta: ContentBlockDelta::TextDelta {
                            text: delta.to_string(),
                        },
                    }));
                }
            }
            "response.output_text.done" => {
                if self.text_block_started {
                    events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                        index: self.text_block_index,
                    }));
                }
            }
            "response.output_item.added" => {
                let item = json.get("item").unwrap_or(&Value::Null);
                if json_str(item, "type") == "reasoning" {
                    self.ensure_thinking_block(&mut events);
                } else if json_str(item, "type") == "function_call" {
                    self.close_thinking_block(&mut events);
                    let output_index = json_u32(&json, "output_index");
                    let block_index = self.next_block_index;
                    self.next_block_index += 1;

                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = json_str(item, "name").to_string();

                    events.push(StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                        index: block_index,
                        content_block: OutputContentBlock::ToolUse {
                            id: call_id,
                            name,
                            input: json!({}),
                            thought_signature: None,
                        },
                    }));

                    self.tool_blocks.insert(
                        output_index,
                        ResponseToolBlockState {
                            block_index,
                            started: true,
                            stopped: false,
                        },
                    );
                }
            }
            "response.function_call_arguments.delta" => {
                let output_index = json_u32(&json, "output_index");
                if let Some(ts) = self.tool_blocks.get(&output_index) {
                    let delta = json_str(&json, "delta");
                    if !delta.is_empty() {
                        events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                            index: ts.block_index,
                            delta: ContentBlockDelta::InputJsonDelta {
                                partial_json: delta.to_string(),
                            },
                        }));
                    }
                }
            }
            "response.output_item.done" => {
                let item = json.get("item").unwrap_or(&Value::Null);
                if let Some(thinking) = self
                    .thinking_block
                    .as_mut()
                    .filter(|_| json_str(item, "type") == "reasoning")
                {
                    let summary = responses_reasoning_summary_text(item);
                    if !summary.is_empty() && !thinking.has_delta {
                        thinking.has_delta = true;
                        events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                            index: thinking.index,
                            delta: ContentBlockDelta::ThinkingDelta { thinking: summary },
                        }));
                    }
                    events.push(StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                        index: thinking.index,
                        delta: ContentBlockDelta::SignatureDelta {
                            signature: item.to_string(),
                        },
                    }));
                    self.close_thinking_block(&mut events);
                    return Ok(events);
                }

                let output_index = json_u32(&json, "output_index");
                if let Some(ts) = self.tool_blocks.get_mut(&output_index) {
                    if !ts.stopped {
                        ts.stopped = true;
                        events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                            index: ts.block_index,
                        }));
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let output_index = json_u32(&json, "output_index");
                if let Some(ts) = self.tool_blocks.get_mut(&output_index) {
                    if !ts.stopped {
                        ts.stopped = true;
                        events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                            index: ts.block_index,
                        }));
                    }
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let resp = json.get("response").unwrap_or(&json);
                if let Some(u) = resp.get("usage") {
                    let usage: OpenAiUsage =
                        serde_json::from_value(u.clone()).map_err(|error| {
                            ApiError::json_deserialize("OpenAI", &self.model, &u.to_string(), error)
                        })?;
                    self.usage = Some(usage.to_api_usage());
                }
                runtime::compaction_scope::record_completed_response()
                    .map_err(|error| ApiError::Configuration(error.to_string()))?;
                let event_type = frame.event_type.as_str();
                let refusal = responses_refusal(resp);
                if runtime::compaction_scope::is_active()
                    && (event_type == "response.failed"
                        || refusal.is_some()
                        || (event_type == "response.incomplete"
                            && resp["incomplete_details"]["reason"] == "content_filter"))
                {
                    return Err(ApiError::ProviderRefusal {
                        provider: "OpenAI-compatible".into(),
                        model: self.model.clone(),
                        category: Some(event_type.into()),
                        explanation: refusal
                            .or_else(|| resp["error"]["message"].as_str().map(str::to_string)),
                        usage: self.usage.clone().map(Box::new),
                    });
                }
                if event_type == "response.incomplete" {
                    self.stop_reason = Some("incomplete".into());
                } else {
                    self.stop_reason = Some(if self.tool_blocks.is_empty() {
                        "end_turn".to_string()
                    } else {
                        "tool_use".to_string()
                    });
                }
            }
            _ => {}
        }

        Ok(events)
    }

    fn ensure_thinking_block(
        &mut self,
        events: &mut Vec<StreamEvent>,
    ) -> &mut ResponseThinkingBlockState {
        if !self.message_started {
            self.message_started = true;
            events.push(StreamEvent::MessageStart(MessageStartEvent {
                message: MessageResponse {
                    id: "responses-stream".to_string(),
                    kind: "message".to_string(),
                    role: "assistant".to_string(),
                    content: Vec::new(),
                    model: self.model.clone(),
                    stop_reason: None,
                    stop_sequence: None,
                    usage: Usage::default(),
                    request_id: None,
                    gateway_request_id: None,
                },
            }));
        }
        if self.thinking_block.is_none() {
            let index = self.next_block_index;
            self.next_block_index += 1;
            self.thinking_block = Some(ResponseThinkingBlockState {
                index,
                is_closed: false,
                has_delta: false,
            });
            events.push(StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index,
                content_block: OutputContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                },
            }));
        }
        self.thinking_block
            .as_mut()
            .expect("thinking block initialized")
    }

    fn close_thinking_block(&mut self, events: &mut Vec<StreamEvent>) {
        if let Some(thinking) = self
            .thinking_block
            .as_mut()
            .filter(|block| !block.is_closed)
        {
            thinking.is_closed = true;
            events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                index: thinking.index,
            }));
        }
    }

    fn ensure_text_block(&mut self, events: &mut Vec<StreamEvent>) {
        if !self.text_block_started {
            self.text_block_started = true;
            self.text_block_index = self.next_block_index;
            self.next_block_index += 1;
            events.push(StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: self.text_block_index,
                content_block: OutputContentBlock::Text {
                    text: String::new(),
                },
            }));
        }
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;

        let mut events = Vec::new();
        self.close_thinking_block(&mut events);
        for ts in self.tool_blocks.values_mut() {
            if ts.started && !ts.stopped {
                ts.stopped = true;
                events.push(StreamEvent::ContentBlockStop(ContentBlockStopEvent {
                    index: ts.block_index,
                }));
            }
        }

        if self.message_started {
            events.push(StreamEvent::MessageDelta(MessageDeltaEvent {
                delta: MessageDelta {
                    stop_reason: Some(
                        self.stop_reason
                            .clone()
                            .unwrap_or_else(|| "end_turn".to_string()),
                    ),
                    stop_sequence: None,
                },
                usage: self.usage.clone().unwrap_or_default(),
            }));
            events.push(StreamEvent::MessageStop(MessageStopEvent {}));
        }

        events
    }
}

fn responses_refusal(response: &Value) -> Option<String> {
    response
        .get("output")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .find_map(|part| {
            (part["type"] == "refusal").then(|| {
                part["refusal"]
                    .as_str()
                    .unwrap_or("provider refusal")
                    .to_string()
            })
        })
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    id: String,
    model: String,
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    role: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ResponseToolCall>,
}

/// vLLM uses `reasoning`; older compatible APIs use `reasoning_content`.
/// Read both separately because a serde alias rejects responses carrying both.
/// Prefer the nonempty current field, with the legacy field as a fallback.
fn normalize_reasoning(
    reasoning: Option<String>,
    reasoning_content: Option<String>,
) -> Option<String> {
    match (reasoning, reasoning_content) {
        (Some(reasoning), _) if !reasoning.is_empty() => Some(reasoning),
        (_, Some(legacy)) => Some(legacy),
        (reasoning, None) => reasoning,
    }
}

#[derive(Debug, Deserialize)]
struct ResponseToolCall {
    id: String,
    function: ResponseToolFunction,
}

#[derive(Debug, Deserialize)]
struct ResponseToolFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    total_tokens: Option<u32>,
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    #[serde(default, deserialize_with = "null_to_default")]
    input_tokens_details: PromptTokensDetails,
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    /// `OpenAI` returns cached token counts inside `prompt_tokens_details`.
    /// Example: `{"prompt_tokens_details": {"cached_tokens": 1234}}`
    /// Some providers (e.g. `DeepSeek`) send an explicit `null` here, which
    /// `#[serde(default)]` alone does not handle, so coerce null to default.
    #[serde(default, deserialize_with = "null_to_default")]
    prompt_tokens_details: PromptTokensDetails,
    #[serde(default)]
    cost_units: Option<u64>,
    #[serde(default)]
    cost_currency: Option<String>,
    #[serde(default)]
    quota: Option<u64>,
}

impl OpenAiUsage {
    const INFERRED_QUOTA_CURRENCY: &'static str = "sudo_point";

    fn effective_cost_units(&self) -> Option<u64> {
        self.cost_units.or(self.quota)
    }

    fn effective_cost_currency(&self) -> Option<String> {
        self.cost_currency.clone().or_else(|| {
            if self.cost_units.is_none() && self.quota.is_some() {
                Some(Self::INFERRED_QUOTA_CURRENCY.to_string())
            } else {
                None
            }
        })
    }

    fn to_api_usage(&self) -> Usage {
        let input = self.prompt_tokens.max(self.input_tokens);
        let cached = self
            .prompt_tokens_details
            .cached_tokens
            .max(self.input_tokens_details.cached_tokens);
        let written = self
            .prompt_tokens_details
            .cache_write_tokens
            .max(self.input_tokens_details.cache_write_tokens);
        Usage {
            reported_total_tokens: self.total_tokens.filter(|total| *total > 0),
            input_tokens: input.saturating_sub(cached).saturating_sub(written),
            cache_creation_input_tokens: written,
            cache_read_input_tokens: cached,
            output_tokens: self.completion_tokens.max(self.output_tokens),
            cost_units: self.effective_cost_units(),
            cost_currency: self.effective_cost_currency(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cache_write_tokens: u32,
    #[serde(default)]
    cached_tokens: u32,
}

/// Coerce an explicit JSON `null` into `T::default()`.
///
/// `#[serde(default)]` only applies when a field is absent, not when it is
/// present with a `null` value. Some OpenAI-compatible providers send
/// `"prompt_tokens_details": null`, so we deserialize through `Option` and
/// fall back to the default.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    id: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    // Azure annotation and terminal frames may omit or null the delta.
    #[serde(default, deserialize_with = "null_to_default")]
    delta: ChunkDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ChunkDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_as_empty_vec")]
    tool_calls: Vec<DeltaToolCall>,
}

#[derive(Debug, Deserialize)]
struct DeltaToolCall {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: DeltaFunction,
}

#[derive(Debug, Default, Deserialize)]
struct DeltaFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Returns true for models known to reject tuning parameters like temperature,
/// `top_p`, `frequency_penalty`, and `presence_penalty`. These are typically
/// reasoning/chain-of-thought models with fixed sampling.
/// Returns true for models known to reject tuning parameters like temperature,
/// `top_p`, `frequency_penalty`, and `presence_penalty`. These are typically
/// reasoning/chain-of-thought models with fixed sampling.
/// Public for benchmarking and testing purposes.
#[must_use]
pub fn is_reasoning_model(model: &str) -> bool {
    let lowered = model.to_ascii_lowercase();
    // Strip any provider/ prefix for the check (e.g. qwen/qwen-qwq -> qwen-qwq)
    let canonical = lowered.rsplit('/').next().unwrap_or(lowered.as_str());
    // OpenAI reasoning models
    canonical.starts_with("o1")
        || canonical.starts_with("o3")
        || canonical.starts_with("o4")
        // xAI reasoning: grok-3-mini always uses reasoning mode
        || canonical == "grok-3-mini"
        // Alibaba DashScope reasoning variants (QwQ + Qwen3-Thinking family)
        || canonical.starts_with("qwen-qwq")
        || canonical.starts_with("qwq")
        || canonical.contains("thinking")
}

/// Returns true for OpenAI-compatible `DeepSeek` V4 models that require prior
/// assistant reasoning to be echoed back as `reasoning_content` in history.
#[must_use]
pub fn model_requires_reasoning_content_in_history(model: &str) -> bool {
    let lowered = model.to_ascii_lowercase();
    let canonical = lowered.rsplit('/').next().unwrap_or(lowered.as_str());
    canonical.starts_with("deepseek-v4") || canonical == "deepseek-flash"
}

/// Strip routing prefix (e.g., "openai/gpt-4" → "gpt-4") for the wire.
/// The prefix is used only to select transport; the backend expects the
/// bare model id.
fn strip_routing_prefix(model: &str) -> &str {
    if let Some(pos) = model.find('/') {
        let prefix = &model[..pos];
        // Only strip if the prefix before "/" is a known routing prefix,
        // not if "/" appears in the middle of the model name for other reasons.
        if matches!(prefix, "openai" | "xai" | "grok" | "qwen" | "kimi") {
            &model[pos + 1..]
        } else {
            model
        }
    } else {
        model
    }
}

/// Estimate the serialized JSON size of a request payload in bytes.
/// This is a pre-flight check to avoid hitting provider-specific size limits.
pub fn estimate_request_body_size(request: &MessageRequest, config: OpenAiCompatConfig) -> usize {
    let payload = build_chat_completion_request(request, config);
    serde_json::to_vec(&payload).map_or(0, |v| v.len())
}

fn estimate_request_body_size_for_format(
    request: &MessageRequest,
    config: OpenAiCompatConfig,
    api_format: ApiFormat,
) -> usize {
    let payload = match api_format {
        ApiFormat::OpenAiResponses => build_responses_request(request),
        _ => build_chat_completion_request(request, config),
    };
    serde_json::to_vec(&payload).map_or(0, |v| v.len())
}

/// Pre-flight check for request body size against provider limits.
/// Returns Ok(()) if the request is within limits, or an error with
/// a clear message about the size limit being exceeded.
pub fn check_request_body_size(
    request: &MessageRequest,
    config: OpenAiCompatConfig,
) -> Result<(), ApiError> {
    let estimated_bytes = estimate_request_body_size(request, config);
    let max_bytes = config.max_request_body_bytes;

    if estimated_bytes > max_bytes {
        Err(ApiError::RequestBodySizeExceeded {
            estimated_bytes,
            max_bytes,
            provider: config.provider_name,
        })
    } else {
        Ok(())
    }
}

/// Merges configured extra body fields into a built request payload.
///
/// Precedence rule (also documented in `docs/models.md`): **additive only**.
/// A key is skipped when the payload builder already set it (`model`,
/// `messages`, `stream`, `tools`, `max_tokens`, or any tuning parameter the
/// caller explicitly requested) or when it is in
/// [`RESERVED_REQUEST_BODY_KEYS`](crate::types::RESERVED_REQUEST_BODY_KEYS),
/// so `extraBody` can never corrupt a request sudocode computed. Keys the
/// builder did not emit (`enable_thinking`, `thinking_budget`, `top_k`, …)
/// are inserted as-is, with their JSON value preserved verbatim.
///
/// A non-object payload (never produced by the builders) is left alone.
pub fn merge_extra_body(payload: &mut Value, extra_body: &Map<String, Value>) {
    if extra_body.is_empty() {
        return;
    }
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    for (key, value) in extra_body {
        if object.contains_key(key) || is_reserved_request_body_key(key) {
            continue;
        }
        object.insert(key.clone(), value.clone());
    }
}

/// Builds a chat completion request payload from a `MessageRequest`.
/// Public for benchmarking purposes.
pub fn build_chat_completion_request(
    request: &MessageRequest,
    config: OpenAiCompatConfig,
) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = request.system.as_ref().filter(|value| !value.is_empty()) {
        messages.push(json!({
            "role": "system",
            "content": system,
        }));
    }
    // Strip routing prefix (e.g., "openai/gpt-4" → "gpt-4") for the wire.
    let wire_model = strip_routing_prefix(&request.model);
    for message in &request.messages {
        messages.extend(translate_message(message, wire_model));
    }
    // Sanitize: drop any `role:"tool"` message that does not have a valid
    // paired `role:"assistant"` with a `tool_calls` entry carrying the same
    // `id` immediately before it (directly or as part of a run of tool
    // results). OpenAI-compatible backends return 400 for orphaned tool
    // messages regardless of how they were produced (compaction, session
    // editing, resume, etc.). We drop rather than error so the request can
    // still proceed with the remaining history intact.
    messages = sanitize_tool_message_pairing(messages);

    // gpt-5* requires `max_completion_tokens`; older OpenAI models accept both.
    // We send the correct field based on the wire model name so gpt-5.x requests
    // don't fail with "unknown field max_tokens".
    let max_tokens_key = if wire_model.starts_with("gpt-5") {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };

    let mut payload = json!({
        "model": wire_model,
        max_tokens_key: request.max_tokens,
        "messages": messages,
        "stream": request.stream,
    });

    if request.stream && should_request_stream_usage(config) {
        payload["stream_options"] = json!({ "include_usage": true });
    }

    if let Some(tools) = &request.tools {
        payload["tools"] =
            Value::Array(tools.iter().map(openai_tool_definition).collect::<Vec<_>>());
    }
    if let Some(tool_choice) = &request.tool_choice {
        payload["tool_choice"] = openai_tool_choice(tool_choice);
    }

    // OpenAI-compatible tuning parameters — only included when explicitly set.
    // Reasoning models (o1/o3/o4/grok-3-mini) reject these params with 400;
    // silently strip them to avoid cryptic provider errors.
    if !is_reasoning_model(&request.model) {
        if let Some(temperature) = request.temperature {
            payload["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p {
            payload["top_p"] = json!(top_p);
        }
        if let Some(frequency_penalty) = request.frequency_penalty {
            payload["frequency_penalty"] = json!(frequency_penalty);
        }
        if let Some(presence_penalty) = request.presence_penalty {
            payload["presence_penalty"] = json!(presence_penalty);
        }
    }
    // stop is generally safe for all providers
    if let Some(stop) = &request.stop {
        if !stop.is_empty() {
            payload["stop"] = json!(stop);
        }
    }
    // reasoning_effort for OpenAI-compatible reasoning models (o4-mini, o3, etc.)
    if let Some(effort) = &request.reasoning_effort {
        payload["reasoning_effort"] = json!(effort);
    }

    payload
}

fn build_responses_request(request: &MessageRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for msg in &request.messages {
        translate_responses_input_message(msg, &mut input);
    }

    let wire_model = strip_routing_prefix(&request.model);
    let instructions = request.system.as_deref().filter(|s| !s.is_empty());

    let mut payload = json!({
        "model": wire_model,
        "input": input,
        "stream": request.stream,
        "max_output_tokens": request.max_tokens,
    });

    if let Some(instructions) = instructions {
        payload["instructions"] = json!(instructions);
    }
    if let Some(tools) = &request.tools {
        payload["tools"] = Value::Array(
            tools
                .iter()
                .map(responses_tool_definition)
                .collect::<Vec<_>>(),
        );
    }
    if let Some(tool_choice) = &request.tool_choice {
        payload["tool_choice"] = responses_tool_choice(tool_choice);
    }
    if !is_reasoning_model(&request.model) {
        if let Some(temperature) = request.temperature {
            payload["temperature"] = json!(temperature);
        }
        if let Some(top_p) = request.top_p {
            payload["top_p"] = json!(top_p);
        }
        if let Some(frequency_penalty) = request.frequency_penalty {
            payload["frequency_penalty"] = json!(frequency_penalty);
        }
        if let Some(presence_penalty) = request.presence_penalty {
            payload["presence_penalty"] = json!(presence_penalty);
        }
    }
    if let Some(stop) = &request.stop {
        if !stop.is_empty() {
            payload["stop"] = json!(stop);
        }
    }
    if let Some(effort) = &request.reasoning_effort {
        payload["reasoning"] = json!({ "effort": effort, "summary": "auto" });
        payload["include"] = json!(["reasoning.encrypted_content"]);
    }

    payload
}

fn translate_responses_input_message(message: &InputMessage, input: &mut Vec<Value>) {
    if message.role.as_str() == "assistant" {
        let mut text_buf = String::new();
        for block in &message.content {
            match block {
                InputContentBlock::Text { text } => text_buf.push_str(text),
                InputContentBlock::ToolUse {
                    id,
                    name,
                    input: args,
                    ..
                } => {
                    flush_responses_text(&mut text_buf, "assistant", input);
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": args.to_string(),
                    }));
                }
                InputContentBlock::ToolResult { .. }
                | InputContentBlock::Image { .. }
                | InputContentBlock::Thinking {
                    signature: None, ..
                }
                // Anthropic ciphertext: this provider issued no such block and
                // has no field to put one in.
                | InputContentBlock::RedactedThinking { .. } => {}
                InputContentBlock::Thinking {
                    signature: Some(signature),
                    ..
                } => {
                    flush_responses_text(&mut text_buf, "assistant", input);
                    if let Some(reasoning) = parse_responses_reasoning_signature(signature) {
                        input.push(reasoning);
                    }
                }
            }
        }
        flush_responses_text(&mut text_buf, "assistant", input);
    } else {
        let mut user_parts: Vec<Value> = Vec::new();
        for block in &message.content {
            match block {
                InputContentBlock::Text { text } => {
                    user_parts.push(json!({ "type": "input_text", "text": text }));
                }
                InputContentBlock::Image { source } => {
                    user_parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", source.media_type, source.data),
                    }));
                }
                InputContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    if !user_parts.is_empty() {
                        input.push(json!({
                            "type": "message",
                            "role": "user",
                            "content": user_parts,
                        }));
                        user_parts = Vec::new();
                    }
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": tool_use_id,
                        "output": flatten_tool_result_content(content),
                    }));
                }
                InputContentBlock::ToolUse { .. }
                | InputContentBlock::Thinking { .. }
                | InputContentBlock::RedactedThinking { .. } => {}
            }
        }
        if !user_parts.is_empty() {
            if user_parts.len() == 1 && user_parts[0]["type"] == "input_text" {
                input.push(json!({"role": "user", "content": user_parts[0]["text"]}));
            } else {
                input.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": user_parts,
                }));
            }
        }
    }
}

fn parse_responses_reasoning_signature(signature: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(signature).ok()?;
    let object = value.as_object()?;
    let reason_type = object.get("type").and_then(Value::as_str)?;
    if reason_type != "reasoning" && !reason_type.starts_with("reasoning.") {
        return None;
    }

    Some(value)
}

fn responses_reasoning_summary_text(item: &Value) -> String {
    item.get("summary")
        .and_then(Value::as_array)
        .map_or_default(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
}

fn flush_responses_text(buf: &mut String, role: &str, input: &mut Vec<Value>) {
    if !buf.is_empty() {
        input.push(json!({"role": role, "content": buf.as_str()}));
        buf.clear();
    }
}

fn responses_tool_definition(tool: &ToolDefinition) -> Value {
    let mut parameters = tool.input_schema.clone();
    normalize_object_schema(&mut parameters);
    let mut def = json!({
        "type": "function",
        "name": tool.name,
        "parameters": parameters,
        // Preserve optional arguments; Responses otherwise attempts strict
        // schema normalization, which can require credential-path overrides.
        "strict": false,
    });
    if let Some(desc) = &tool.description {
        def["description"] = json!(desc);
    }
    def
}

fn responses_tool_choice(tool_choice: &ToolChoice) -> Value {
    match tool_choice {
        ToolChoice::Auto => Value::String("auto".to_string()),
        ToolChoice::Any => Value::String("required".to_string()),
        ToolChoice::Tool { name } => json!({
            "type": "function",
            "name": name,
        }),
    }
}

/// Returns true for models that do NOT support the `is_error` field in tool results.
/// kimi models (via Moonshot AI/Dashscope) reject this field with 400 Bad Request.
/// Returns true for models that do NOT support the `is_error` field in tool results.
/// kimi models (via Moonshot AI/Dashscope) reject this field with 400 Bad Request.
/// Public for benchmarking and testing purposes.
#[must_use]
pub fn model_rejects_is_error_field(model: &str) -> bool {
    let lowered = model.to_ascii_lowercase();
    // Strip any provider/ prefix for the check
    let canonical = lowered.rsplit('/').next().unwrap_or(lowered.as_str());
    // kimi models (kimi-k2.5, kimi-k1.5, kimi-moonshot, etc.)
    canonical.starts_with("kimi")
}

/// Translates an `InputMessage` into OpenAI-compatible message format.
/// Public for benchmarking purposes.
#[must_use]
pub fn translate_message(message: &InputMessage, model: &str) -> Vec<Value> {
    if message.role.as_str() == "assistant" {
        translate_assistant_message(message, model)
    } else {
        translate_user_message(message, !model_rejects_is_error_field(model))
    }
}

fn translate_assistant_message(message: &InputMessage, model: &str) -> Vec<Value> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut saw_thinking = false;
    let mut tool_calls = Vec::new();
    for block in &message.content {
        match block {
            InputContentBlock::Text { text: value } => text.push_str(value),
            InputContentBlock::Thinking {
                thinking: value, ..
            } => {
                saw_thinking = true;
                reasoning.push_str(value);
            }
            // Nothing to add to `reasoning_content`: the payload is opaque
            // to everyone but the Anthropic account that produced it.
            InputContentBlock::RedactedThinking { .. }
            | InputContentBlock::ToolResult { .. }
            | InputContentBlock::Image { .. } => {}
            InputContentBlock::ToolUse {
                id, name, input, ..
            } => tool_calls.push(json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": input.to_string(),
                }
            })),
        }
    }
    let include_reasoning = model_requires_reasoning_content_in_history(model)
        && (saw_thinking || !tool_calls.is_empty());
    if text.is_empty() && tool_calls.is_empty() && !include_reasoning {
        Vec::new()
    } else {
        // When tool_calls are present, use empty string instead of None for content.
        // Some providers (e.g., Gemini via OpenAI-compatible endpoint) fail to handle
        // content: null properly, resulting in empty SSE stream responses.
        let content = if !text.is_empty() {
            Some(text)
        } else if !tool_calls.is_empty() {
            Some(String::new())
        } else {
            None
        };
        let mut msg = serde_json::json!({
            "role": "assistant",
            "content": content,
        });
        if include_reasoning {
            msg["reasoning_content"] = json!(reasoning);
        }
        // Only include tool_calls when non-empty: some providers reject
        // assistant messages with an explicit empty tool_calls array.
        if !tool_calls.is_empty() {
            msg["tool_calls"] = json!(tool_calls);
        }
        vec![msg]
    }
}

fn translate_user_message(message: &InputMessage, supports_is_error: bool) -> Vec<Value> {
    // Collect text + image blocks into a single user message with a
    // content array, and tool results as separate tool messages.
    let mut user_parts = Vec::new();
    let mut messages = Vec::new();

    for block in &message.content {
        match block {
            InputContentBlock::Text { text } => {
                user_parts.push(json!({ "type": "text", "text": text }));
            }
            InputContentBlock::Image { source } => {
                let data_url = format!("data:{};base64,{}", source.media_type, source.data);
                user_parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": data_url }
                }));
            }
            InputContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                // Flush any accumulated user parts before the tool result.
                if !user_parts.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": user_parts,
                    }));
                    user_parts = Vec::new();
                }
                let mut msg = json!({
                    "role": "tool",
                    "tool_call_id": tool_use_id,
                    "content": flatten_tool_result_content(content),
                });
                if supports_is_error {
                    msg["is_error"] = json!(is_error);
                }
                messages.push(msg);
            }
            InputContentBlock::Thinking { .. }
            | InputContentBlock::RedactedThinking { .. }
            | InputContentBlock::ToolUse { .. } => {}
        }
    }

    // Flush remaining user parts.
    if !user_parts.is_empty() {
        // Optimise: if only a single text part, use a plain string
        // for compatibility with providers that don't support arrays.
        if user_parts.len() == 1 && user_parts[0]["type"] == "text" {
            messages.push(json!({
                "role": "user",
                "content": user_parts[0]["text"],
            }));
        } else {
            messages.push(json!({
                "role": "user",
                "content": user_parts,
            }));
        }
    }

    messages
}

/// Remove `role:"tool"` messages from `messages` that have no valid paired
/// `role:"assistant"` message with a matching `tool_calls[].id` immediately
/// preceding them. This is a last-resort safety net at the request-building
/// layer — the compaction boundary fix (6e301c8) prevents the most common
/// producer path, but resume, session editing, or future compaction variants
/// could still create orphaned tool messages.
///
/// Algorithm: scan left-to-right. For each `role:"tool"` message, check the
/// immediately preceding non-tool message. If it's `role:"assistant"` with a
/// `tool_calls` array containing an entry whose `id` matches the tool
/// message's `tool_call_id`, the pair is valid and both are kept. Otherwise
/// the tool message is dropped.
/// Remove `role:"tool"` messages from `messages` that have no valid paired
/// `role:"assistant"` message with a matching `tool_calls[].id` immediately
/// preceding them. Public for benchmarking purposes.
pub fn sanitize_tool_message_pairing(messages: Vec<Value>) -> Vec<Value> {
    // Collect indices of tool messages that are orphaned.
    let mut drop_indices = std::collections::HashSet::new();
    for (i, msg) in messages.iter().enumerate() {
        if msg.get("role").and_then(|v| v.as_str()) != Some("tool") {
            continue;
        }
        let tool_call_id = msg
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Find the nearest preceding non-tool message.
        let preceding = messages[..i]
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(|v| v.as_str()) != Some("tool"));
        // A tool message is considered paired when:
        // (a) the nearest preceding non-tool message is an assistant message
        //     whose `tool_calls` array contains an entry with the matching id, OR
        // (b) there's no clear preceding context (e.g. the message comes right
        //     after a user turn — this can happen with translated mixed-content
        //     user messages). In case (b) we allow the message through rather
        //     than silently dropping potentially valid history.
        let preceding_role = preceding
            .and_then(|m| m.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Only apply sanitization when the preceding message is an assistant
        // turn (the invariant is: assistant-with-tool_calls must precede tool).
        // If the preceding is something else (user, system) don't drop — it
        // may be a valid translation artifact or a path we don't understand.
        if preceding_role != "assistant" {
            continue;
        }
        let paired = preceding
            .and_then(|m| m.get("tool_calls").and_then(|tc| tc.as_array()))
            .is_some_and(|tool_calls| {
                tool_calls
                    .iter()
                    .any(|tc| tc.get("id").and_then(|v| v.as_str()) == Some(tool_call_id))
            });
        if !paired {
            drop_indices.insert(i);
        }
    }
    if drop_indices.is_empty() {
        return messages;
    }
    messages
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !drop_indices.contains(i))
        .map(|(_, m)| m)
        .collect()
}

/// Flattens tool result content blocks into a single string.
/// Optimized to pre-allocate capacity and avoid intermediate `Vec` construction.
#[must_use]
pub fn flatten_tool_result_content(content: &[ToolResultContentBlock]) -> String {
    // Pre-calculate total capacity needed to avoid reallocations
    let total_len: usize = content
        .iter()
        .map(|block| match block {
            ToolResultContentBlock::Text { text } => text.len(),
            ToolResultContentBlock::Json { value } => value.to_string().len(),
            ToolResultContentBlock::ToolReference { .. } => 0,
        })
        .sum();

    // Add capacity for newlines between blocks
    let capacity = total_len + content.len().saturating_sub(1);

    let mut result = String::with_capacity(capacity);
    for block in content {
        match block {
            ToolResultContentBlock::Text { text } => {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str(text);
            }
            ToolResultContentBlock::Json { value } => {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str(&value.to_string());
            }
            ToolResultContentBlock::ToolReference { .. } => {}
        }
    }
    result
}

/// Recursively ensure every object-type node in a JSON Schema has
/// `"properties"` (at least `{}`) and `"additionalProperties": false`.
/// The `OpenAI` `/responses` endpoint validates schemas strictly and rejects
/// objects that omit these fields; `/chat/completions` is lenient but also
/// accepts them, so we normalise unconditionally.
fn normalize_object_schema(schema: &mut Value) {
    if let Some(obj) = schema.as_object_mut() {
        if obj.get("type").and_then(Value::as_str) == Some("object") {
            obj.entry("properties").or_insert_with(|| json!({}));
            obj.entry("additionalProperties")
                .or_insert(Value::Bool(false));
        }
        // Recurse into properties values
        if let Some(props) = obj.get_mut("properties") {
            if let Some(props_obj) = props.as_object_mut() {
                let keys: Vec<String> = props_obj.keys().cloned().collect();
                for k in keys {
                    if let Some(v) = props_obj.get_mut(&k) {
                        normalize_object_schema(v);
                    }
                }
            }
        }
        // Recurse into items (arrays)
        if let Some(items) = obj.get_mut("items") {
            normalize_object_schema(items);
        }
    }
}

fn openai_tool_definition(tool: &ToolDefinition) -> Value {
    let mut parameters = tool.input_schema.clone();
    normalize_object_schema(&mut parameters);
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": parameters,
            // Keep the same optional-argument contract through gateways that
            // translate Chat Completions function tools into Responses tools.
            "strict": false,
        }
    })
}

fn openai_tool_choice(tool_choice: &ToolChoice) -> Value {
    match tool_choice {
        ToolChoice::Auto => Value::String("auto".to_string()),
        ToolChoice::Any => Value::String("required".to_string()),
        ToolChoice::Tool { name } => json!({
            "type": "function",
            "function": { "name": name },
        }),
    }
}

fn should_request_stream_usage(config: OpenAiCompatConfig) -> bool {
    matches!(config.provider_name, "OpenAI")
}

fn normalize_response(
    model: &str,
    response: ChatCompletionResponse,
) -> Result<MessageResponse, ApiError> {
    let choice = response
        .choices
        .into_iter()
        .next()
        .ok_or(ApiError::InvalidSseFrame(
            "chat completion response missing choices",
        ))?;
    let mut content = Vec::new();
    if let Some(thinking) =
        normalize_reasoning(choice.message.reasoning, choice.message.reasoning_content)
            .filter(|value| !value.is_empty())
    {
        content.push(OutputContentBlock::Thinking {
            thinking,
            signature: None,
        });
    }
    if let Some(text) = choice.message.content.filter(|value| !value.is_empty()) {
        if let Some(mut parser) = InlineReasoning::for_model(model).filter(|_| content.is_empty()) {
            let mut segments = parser.push(&text);
            segments.extend(parser.finish()?);
            for (reasoning, text) in segments {
                content.push(if reasoning {
                    OutputContentBlock::Thinking {
                        thinking: text,
                        signature: None,
                    }
                } else {
                    OutputContentBlock::Text { text }
                });
            }
        } else {
            content.push(OutputContentBlock::Text { text });
        }
    }
    for tool_call in choice.message.tool_calls {
        content.push(OutputContentBlock::ToolUse {
            id: tool_call.id,
            name: tool_call.function.name,
            input: parse_tool_arguments(&tool_call.function.arguments),
            thought_signature: None,
        });
    }

    Ok(MessageResponse {
        id: response.id,
        kind: "message".to_string(),
        role: choice.message.role,
        content,
        model: response.model.if_empty_then(model.to_string()),
        stop_reason: choice
            .finish_reason
            .map(|value| normalize_finish_reason(&value)),
        stop_sequence: None,
        usage: response
            .usage
            .as_ref()
            .map_or(Usage::default(), OpenAiUsage::to_api_usage),
        request_id: None,
        gateway_request_id: None,
    })
}

fn parse_tool_arguments(arguments: &str) -> Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| json!({ "raw": arguments }))
}

fn json_str<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn json_u32(v: &Value, key: &str) -> u32 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0) as u32
}

async fn collect_response_stream(
    stream: &mut MessageStream,
    request: &MessageRequest,
) -> Result<MessageResponse, ApiError> {
    let mut accumulator = ResponseAccumulator::new("openai-responses", &request.model);
    while let Some(event) = stream.next_event().await? {
        accumulator.push(event);
    }
    accumulator.finish(stream.request_id().map(ToString::to_string))
}

fn next_sse_frame(buffer: &mut Vec<u8>) -> Option<String> {
    let separator = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|position| (position, 2))
        .or_else(|| {
            buffer
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| (position, 4))
        })?;

    let (position, separator_len) = separator;
    let frame = buffer.drain(..position + separator_len).collect::<Vec<_>>();
    let frame_len = frame.len().saturating_sub(separator_len);
    Some(String::from_utf8_lossy(&frame[..frame_len]).into_owned())
}

enum ChatSseFrame {
    Chunk(ChatCompletionChunk),
    Done,
    Ignored,
}

fn parse_sse_frame(frame: &str, provider: &str, model: &str) -> Result<ChatSseFrame, ApiError> {
    let trimmed = frame.trim();
    if trimmed.is_empty() {
        return Ok(ChatSseFrame::Ignored);
    }

    let mut data_lines = Vec::new();
    let mut has_event_line = false;
    for line in trimmed.lines() {
        if line.starts_with(':') {
            continue;
        }
        if line.starts_with("event:") {
            has_event_line = true;
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }
    if data_lines.is_empty() {
        // No `data:` lines at all. If the frame is not even SSE-shaped the
        // server sent something else entirely (an HTML error page from a
        // proxy, or a bare JSON error body). Surface it instead of silently
        // dropping it.
        if !has_event_line {
            if let Some(error) = crate::sse::detect_non_sse_error(trimmed) {
                return Err(error);
            }
        }
        return Ok(ChatSseFrame::Ignored);
    }
    let payload = data_lines.join("\n");
    if payload == "[DONE]" {
        return Ok(ChatSseFrame::Done);
    }
    // Some backends embed an error object in a data: frame instead of using an
    // HTTP error status. Surface the error message directly rather than letting
    // ChatCompletionChunk deserialization fail with a cryptic 'missing field' error.
    if let Ok(raw) = serde_json::from_str::<serde_json::Value>(&payload) {
        // The compatibility decoder defaults missing counters to zero. Check
        // presence before normalization so explicit zero remains distinguishable.
        if !raw["usage"].is_null() && runtime::managed_dispatch::enabled() {
            let usage = &raw["usage"];
            let valid = usage["prompt_tokens"]
                .as_u64()
                .zip(usage["completion_tokens"].as_u64())
                .and_then(|(input, output)| input.checked_add(output))
                .is_some_and(|sum| Some(sum) == usage["total_tokens"].as_u64());
            if !valid {
                return Err(ApiError::incomplete_stream(
                    provider,
                    model,
                    "incomplete managed usage",
                ));
            }
        }
        if let Some(err_obj) = raw.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("provider returned an error in stream")
                .to_string();
            let code = err_obj
                .get("code")
                .and_then(serde_json::Value::as_u64)
                .map(|c| c as u16);
            let status = reqwest::StatusCode::from_u16(code.unwrap_or(400))
                .unwrap_or(reqwest::StatusCode::BAD_REQUEST);
            return Err(ApiError::Api {
                status,
                error_type: ProviderErrorBody::kind_from_json(err_obj),
                message: Some(msg),
                request_id: None,
                body: payload.clone(),
                retryable: false,
                suggested_action: suggested_action_for_status(status),
                retry_after: None,
            });
        }
    }
    serde_json::from_str::<ChatCompletionChunk>(&payload)
        .map(ChatSseFrame::Chunk)
        .map_err(|error| ApiError::json_deserialize(provider, model, &payload, error))
}

fn read_env_non_empty(key: &str) -> Result<Option<String>, ApiError> {
    match std::env::var(key) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(super::dotenv_value(key)),
        Err(error) => Err(ApiError::from(error)),
    }
}

#[must_use]
pub fn read_base_url(config: OpenAiCompatConfig) -> String {
    std::env::var(config.base_url_env).unwrap_or_else(|_| config.default_base_url.to_string())
}

fn chat_completions_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

fn responses_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/responses")
    }
}

fn endpoint_for_format(base_url: &str, api_format: ApiFormat) -> String {
    match api_format {
        ApiFormat::OpenAiResponses => responses_endpoint(base_url),
        _ => chat_completions_endpoint(base_url),
    }
}

async fn expect_success(response: reqwest::Response) -> Result<reqwest::Response, ApiError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let request_id = request_id_from_headers(response.headers());
    let retry_after = parse_retry_after(response.headers());
    let body = response.text().await.unwrap_or_default();
    let parsed_error = serde_json::from_str::<ProviderErrorEnvelope>(&body).ok();
    let retryable = crate::error::is_retryable_http_status(status.as_u16())
        || crate::error::is_retryable_masked_400(status, &body);

    let suggested_action = suggested_action_for_status(status);

    Err(ApiError::Api {
        status,
        error_type: parsed_error.as_ref().and_then(|error| error.error.kind()),
        message: parsed_error
            .as_ref()
            .and_then(|error| error.error.message.clone()),
        request_id,
        body,
        retryable,
        suggested_action,
        retry_after,
    })
}

/// Generate a suggested user action based on the HTTP status code and error context.
/// This provides actionable guidance when API requests fail.
fn suggested_action_for_status(status: reqwest::StatusCode) -> Option<String> {
    match status.as_u16() {
        401 => Some("Check API key is set correctly and has not expired".to_string()),
        403 => Some("Verify API key has required permissions for this operation".to_string()),
        413 => Some("Reduce prompt size or context window before retrying".to_string()),
        429 => Some("Wait a moment before retrying; consider reducing request rate".to_string()),
        500 => Some("Provider server error - retry after a brief wait".to_string()),
        502..=504 => Some("Provider gateway error - retry after a brief wait".to_string()),
        _ => None,
    }
}

fn normalize_finish_reason(value: &str) -> String {
    match value {
        "stop" => "end_turn",
        "tool_calls" => "tool_use",
        other => other,
    }
    .to_string()
}

fn format_error_chain(error: &dyn std::error::Error) -> String {
    let mut chain = vec![error.to_string()];
    let mut source = error.source();
    while let Some(err) = source {
        chain.push(err.to_string());
        source = err.source();
    }
    chain.join(" -> ")
}

trait StringExt {
    fn if_empty_then(self, fallback: String) -> String;
}

impl StringExt for String {
    fn if_empty_then(self, fallback: String) -> String {
        if self.is_empty() {
            fallback
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_chat_completion_request, build_responses_request, chat_completions_endpoint,
        is_reasoning_model, model_requires_reasoning_content_in_history, normalize_finish_reason,
        normalize_response, openai_tool_choice, parse_tool_arguments, ChatStreamState,
        OpenAiCompatClient, OpenAiCompatConfig, ResponsesSseFrame, ResponsesStreamState,
    };
    use crate::error::ApiError;
    use crate::types::{
        ContentBlockDelta, ContentBlockDeltaEvent, ContentBlockStartEvent, ContentBlockStopEvent,
        InputContentBlock, InputMessage, MessageRequest, OutputContentBlock, StreamEvent,
        ToolChoice, ToolDefinition, ToolResultContentBlock,
    };
    use serde_json::json;
    use std::sync::{Mutex, OnceLock};

    #[test]
    fn request_translation_uses_openai_compatible_shape() {
        let payload = build_chat_completion_request(
            &MessageRequest {
                model: "grok-3".to_string(),
                max_tokens: 64,
                messages: vec![InputMessage {
                    role: "user".to_string(),
                    content: vec![
                        InputContentBlock::Text {
                            text: "hello".to_string(),
                        },
                        InputContentBlock::ToolResult {
                            tool_use_id: "tool_1".to_string(),
                            content: vec![ToolResultContentBlock::Json {
                                value: json!({"ok": true}),
                            }],
                            is_error: false,
                        },
                    ],
                }],
                system: Some("be helpful".to_string()),
                tools: Some(vec![ToolDefinition {
                    name: "weather".to_string(),
                    description: Some("Get weather".to_string()),
                    input_schema: json!({"type": "object"}),
                    defer_loading: false,
                }]),
                tool_choice: Some(ToolChoice::Auto),
                stream: false,
                ..Default::default()
            },
            OpenAiCompatConfig::xai(),
        );

        assert_eq!(payload["messages"][0]["role"], json!("system"));
        assert_eq!(payload["messages"][1]["role"], json!("user"));
        assert_eq!(payload["messages"][2]["role"], json!("tool"));
        assert_eq!(payload["tools"][0]["type"], json!("function"));
        assert_eq!(payload["tool_choice"], json!("auto"));
    }

    #[test]
    fn model_requires_reasoning_content_in_history_detects_deepseek_v4_models() {
        let positive = [
            "deepseek-v4-flash",
            "deepseek-v4-pro",
            "deepseek-flash",
            "openai/deepseek-v4-pro",
            "deepseek/deepseek-v4-flash",
        ];
        let negative = [
            "deepseek-reasoner",
            "deepseek-chat",
            "deepseek-flash-custom",
            "gpt-4o",
            "claude-sonnet-4-6",
        ];
        for model in positive {
            assert!(model_requires_reasoning_content_in_history(model));
        }
        for model in negative {
            assert!(!model_requires_reasoning_content_in_history(model));
        }
    }

    #[test]
    fn legacy_deepseek_reasoner_request_omits_reasoning_content_for_assistant_history() {
        let request = assistant_history_with_thinking_request("deepseek-reasoner");
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        let assistant = &payload["messages"][0];
        assert_eq!(assistant["role"], json!("assistant"));
        assert!(assistant.get("reasoning_content").is_none());
    }

    #[test]
    fn deepseek_v4_pro_request_includes_reasoning_content_for_assistant_history() {
        for model in [
            "openai/deepseek-v4-pro",
            "deepseek-flash",
            "deepseek/deepseek-flash",
        ] {
            let request = assistant_history_with_thinking_request(model);
            let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
            let assistant = &payload["messages"][0];
            assert_eq!(
                assistant["reasoning_content"],
                json!("prior reasoning"),
                "{model}"
            );
            assert_eq!(assistant["content"], json!("answer"), "{model}");
        }
    }

    #[test]
    fn deepseek_v4_request_replays_empty_reasoning_content_for_tool_call_history() {
        let request = MessageRequest {
            model: "deepseek-v4-flash".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![
                    InputContentBlock::Thinking {
                        thinking: String::new(),
                        signature: None,
                    },
                    InputContentBlock::ToolUse {
                        id: "call_123".to_string(),
                        name: "glob_search".to_string(),
                        input: json!({"pattern": "**/*skill*"}),
                        thought_signature: None,
                    },
                ],
            }],
            stream: false,
            ..Default::default()
        };

        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        let assistant = &payload["messages"][0];

        assert_eq!(assistant["role"], json!("assistant"));
        assert_eq!(assistant["reasoning_content"], json!(""));
        assert_eq!(assistant["tool_calls"][0]["id"], json!("call_123"));
    }

    #[test]
    fn deepseek_v4_request_adds_empty_reasoning_content_for_tool_call_history_without_thinking() {
        let request = MessageRequest {
            model: "deepseek-v4-flash".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![InputContentBlock::ToolUse {
                    id: "call_123".to_string(),
                    name: "glob_search".to_string(),
                    input: json!({"pattern": "**/*skill*"}),
                    thought_signature: None,
                }],
            }],
            stream: false,
            ..Default::default()
        };

        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        let assistant = &payload["messages"][0];

        assert_eq!(assistant["role"], json!("assistant"));
        assert_eq!(assistant["reasoning_content"], json!(""));
        assert_eq!(assistant["tool_calls"][0]["id"], json!("call_123"));
    }

    #[test]
    fn non_streaming_response_with_reasoning_content_emits_thinking_block_first() {
        let response = super::ChatCompletionResponse {
            id: "chatcmpl_reasoning".to_string(),
            model: "deepseek-v4-pro".to_string(),
            choices: vec![super::ChatChoice {
                message: super::ChatMessage {
                    role: "assistant".to_string(),
                    content: Some("final answer".to_string()),
                    reasoning: None,
                    reasoning_content: Some("hidden thought".to_string()),
                    tool_calls: Vec::new(),
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: None,
        };

        let normalized = normalize_response("deepseek-v4-pro", response).expect("normalized");
        assert_eq!(
            normalized.content,
            vec![
                OutputContentBlock::Thinking {
                    thinking: "hidden thought".to_string(),
                    signature: None,
                },
                OutputContentBlock::Text {
                    text: "final answer".to_string(),
                },
            ]
        );
    }

    #[test]
    fn non_streaming_usage_quota_maps_to_sudo_point_cost() {
        let response = super::ChatCompletionResponse {
            id: "chatcmpl_cost".to_string(),
            model: "sudorouter-model".to_string(),
            choices: vec![super::ChatChoice {
                message: super::ChatMessage {
                    role: "assistant".to_string(),
                    content: Some("final answer".to_string()),
                    reasoning: None,
                    reasoning_content: None,
                    tool_calls: Vec::new(),
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(super::OpenAiUsage {
                prompt_tokens: 10,
                completion_tokens: 4,
                prompt_tokens_details: super::PromptTokensDetails {
                    cached_tokens: 3,
                    ..Default::default()
                },
                cost_units: None,
                cost_currency: None,
                quota: Some(698),
                ..Default::default()
            }),
        };

        let normalized = normalize_response("sudorouter-model", response).expect("normalized");

        assert_eq!(normalized.usage.input_tokens, 7);
        assert_eq!(normalized.usage.output_tokens, 4);
        assert_eq!(normalized.usage.cache_read_input_tokens, 3);
        assert_eq!(normalized.usage.cost_units, Some(698));
        assert_eq!(
            normalized.usage.cost_currency.as_deref(),
            Some("sudo_point")
        );
    }

    #[test]
    fn usage_cost_units_take_precedence_over_quota() {
        let usage = super::OpenAiUsage {
            prompt_tokens: 10,
            completion_tokens: 4,
            prompt_tokens_details: super::PromptTokensDetails {
                cached_tokens: 3,
                ..Default::default()
            },
            cost_units: Some(43_700),
            cost_currency: None,
            quota: Some(698),
            ..Default::default()
        }
        .to_api_usage();

        assert_eq!(usage.cost_units, Some(43_700));
        assert_eq!(usage.cost_currency, None);
    }

    #[test]
    fn usage_deserializes_with_explicit_null_prompt_tokens_details() {
        // Some providers (e.g. DeepSeek) return an explicit `null` here, which
        // `#[serde(default)]` alone does not handle.
        let usage: super::OpenAiUsage = serde_json::from_str(
            r#"{"prompt_tokens":7458,"total_tokens":7467,"completion_tokens":9,"prompt_tokens_details":null}"#,
        )
        .expect("usage with null prompt_tokens_details should parse");

        let usage = usage.to_api_usage();
        assert_eq!(usage.input_tokens, 7458);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }

    #[test]
    fn usage_explicit_cost_currency_takes_precedence_over_inferred_sudo_point() {
        let usage = super::OpenAiUsage {
            prompt_tokens: 10,
            completion_tokens: 4,
            prompt_tokens_details: super::PromptTokensDetails {
                cached_tokens: 3,
                ..Default::default()
            },
            cost_units: None,
            cost_currency: Some("custom_point".to_string()),
            quota: Some(698),
            ..Default::default()
        }
        .to_api_usage();

        assert_eq!(usage.cost_units, Some(698));
        assert_eq!(usage.cost_currency.as_deref(), Some("custom_point"));
    }

    #[test]
    fn streaming_usage_chunk_maps_quota_to_sudo_point_cost() {
        let mut state = ChatStreamState::new("sudorouter-model".to_string());
        let _ = state
            .ingest_chunk(super::ChatCompletionChunk {
                id: "chatcmpl_stream_cost".to_string(),
                model: Some("sudorouter-model".to_string()),
                choices: vec![super::ChunkChoice {
                    delta: super::ChunkDelta {
                        content: Some("answer".to_string()),
                        reasoning: None,
                        reasoning_content: None,
                        tool_calls: Vec::new(),
                    },
                    finish_reason: None,
                }],
                usage: None,
            })
            .expect("text chunk");
        let _ = state
            .ingest_chunk(super::ChatCompletionChunk {
                id: "chatcmpl_stream_cost".to_string(),
                model: None,
                choices: Vec::new(),
                usage: Some(super::OpenAiUsage {
                    prompt_tokens: 10,
                    completion_tokens: 4,
                    prompt_tokens_details: super::PromptTokensDetails {
                        cached_tokens: 3,
                        ..Default::default()
                    },
                    cost_units: None,
                    cost_currency: None,
                    quota: Some(698),
                    ..Default::default()
                }),
            })
            .expect("usage chunk");
        let events = state.finish().expect("finish");

        let usage = events
            .iter()
            .find_map(|event| match event {
                StreamEvent::MessageDelta(delta) => Some(&delta.usage),
                _ => None,
            })
            .expect("message delta usage");
        assert_eq!(usage.cost_units, Some(698));
        assert_eq!(usage.cost_currency.as_deref(), Some("sudo_point"));
    }

    /// A gateway that ignores `stream: true` and answers with the whole chat
    /// completion. The answer is complete and already billed; matching no SSE
    /// frame and reporting nothing left the caller re-sending the entire
    /// conversation to get a reply it had already received.
    #[test]
    fn a_whole_chat_completion_sent_instead_of_a_stream_becomes_events() {
        let body = concat!(
            "{\"id\":\"chatcmpl_unframed\",\"object\":\"chat.completion\",",
            "\"model\":\"deepseek-v4-pro\",\"choices\":[{\"index\":0,\"message\":{",
            "\"role\":\"assistant\",\"content\":\"Summary.\",\"tool_calls\":[{",
            "\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"glob_search\",",
            "\"arguments\":\"{\\\"pattern\\\":\\\"**/*\\\"}\"}}]},",
            "\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":40,",
            "\"completion_tokens\":6,\"prompt_tokens_details\":{\"cached_tokens\":32}}}"
        );

        let mut parser = super::OpenAiSseParser::with_context("Sudorouter", "deepseek-v4-pro");
        assert!(
            parser
                .push(body.as_bytes())
                .expect("a whole body is not an error")
                .is_empty(),
            "an unframed body cannot be read until the stream ends"
        );
        let mut state = ChatStreamState::new("deepseek-v4-pro".to_string());
        let mut events = Vec::new();
        for chunk in parser.finish().expect("a complete completion should parse") {
            events.extend(state.ingest_chunk(chunk).expect("ingest"));
        }
        events.extend(state.finish().expect("finish"));

        let text = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                    delta: ContentBlockDelta::TextDelta { text },
                    ..
                }) => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "Summary.");
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                    content_block: OutputContentBlock::ToolUse { name, .. },
                    ..
                }) if name == "glob_search"
            )),
            "the tool call must survive the reshaping: {events:?}"
        );
        let delta = events
            .iter()
            .find_map(|event| match event {
                StreamEvent::MessageDelta(delta) => Some(delta),
                _ => None,
            })
            .expect("message delta");
        assert_eq!(delta.delta.stop_reason.as_deref(), Some("tool_use"));
        // The cache read is the whole reason this matters: reporting nothing and
        // re-sending would have thrown away a 32-token hit and paid to write it
        // again.
        assert_eq!(delta.usage.cache_read_input_tokens, 32);
        assert_eq!(delta.usage.output_tokens, 6);
    }

    /// The other thing a gateway answers a streaming request with: an error
    /// envelope, unframed. Reporting that as an incomplete stream would mark it
    /// retryable and re-upload the conversation to be told the same thing.
    #[test]
    fn an_unframed_error_body_surfaces_the_error_not_a_truncation() {
        let mut parser = super::OpenAiSseParser::with_context("Sudorouter", "deepseek-v4-pro");
        let body = "{\"error\":{\"message\":\"context too long\",\
                    \"type\":\"invalid_request_error\",\"code\":400}}";
        assert!(parser.push(body.as_bytes()).expect("held back").is_empty());

        let error = parser.finish().expect_err("an error body is an error");

        match error {
            ApiError::Api {
                status,
                message,
                retryable,
                ..
            } => {
                assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
                assert_eq!(message.as_deref(), Some("context too long"));
                assert!(!retryable, "a 400 must not be retried");
            }
            other => panic!("expected the provider's error, got {other:?}"),
        }
    }

    /// A whole body that got cut off mid-object is the one unframed case worth
    /// retrying, and `finish` is the only place it can be noticed — `push`
    /// holds whole JSON bodies back, so nothing else ever sees these bytes.
    #[test]
    fn a_truncated_unframed_body_is_reported_as_an_incomplete_stream() {
        let mut parser = super::OpenAiSseParser::with_context("Sudorouter", "deepseek-v4-pro");
        let body = "{\"id\":\"chatcmpl_cut\",\"choices\":[{\"message\":{\"content\":\"half a re";
        assert!(parser.push(body.as_bytes()).expect("held back").is_empty());

        let error = parser
            .finish()
            .expect_err("a truncated body must not read as a successful empty turn");

        assert!(
            matches!(error, ApiError::IncompleteStream { .. }),
            "expected IncompleteStream, got {error:?}"
        );
        assert!(error.is_retryable(), "a truncation is transient");
    }

    #[test]
    fn streaming_chunks_with_reasoning_content_emit_thinking_block_events_before_text() {
        let mut state = ChatStreamState::new("deepseek-v4-pro".to_string());
        let mut events = state
            .ingest_chunk(super::ChatCompletionChunk {
                id: "chatcmpl_stream_reasoning".to_string(),
                model: Some("deepseek-v4-pro".to_string()),
                choices: vec![super::ChunkChoice {
                    delta: super::ChunkDelta {
                        content: None,
                        reasoning: None,
                        reasoning_content: Some("think".to_string()),
                        tool_calls: Vec::new(),
                    },
                    finish_reason: None,
                }],
                usage: None,
            })
            .expect("reasoning chunk");
        events.extend(
            state
                .ingest_chunk(super::ChatCompletionChunk {
                    id: "chatcmpl_stream_reasoning".to_string(),
                    model: None,
                    choices: vec![super::ChunkChoice {
                        delta: super::ChunkDelta {
                            content: Some(" answer".to_string()),
                            reasoning: None,
                            reasoning_content: None,
                            tool_calls: Vec::new(),
                        },
                        finish_reason: Some("stop".to_string()),
                    }],
                    usage: None,
                })
                .expect("text chunk"),
        );
        events.extend(state.finish().expect("finish"));

        assert!(matches!(events[0], StreamEvent::MessageStart(_)));
        assert!(matches!(
            events[1],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 0,
                content_block: OutputContentBlock::Thinking { .. },
            })
        ));
        assert!(matches!(
            events[2],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 0,
                delta: ContentBlockDelta::ThinkingDelta { .. },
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
                content_block: OutputContentBlock::Text { .. },
            })
        ));
        assert!(matches!(
            events[5],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 1,
                delta: ContentBlockDelta::TextDelta { .. },
            })
        ));
        assert!(matches!(
            events[6],
            StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 1 })
        ));
    }

    #[test]
    fn streaming_chunk_with_empty_reasoning_content_still_emits_thinking_block() {
        let mut state = ChatStreamState::new("deepseek-v4-flash".to_string());
        let mut events = state
            .ingest_chunk(super::ChatCompletionChunk {
                id: "chatcmpl_stream_empty_reasoning".to_string(),
                model: Some("deepseek-v4-flash".to_string()),
                choices: vec![super::ChunkChoice {
                    delta: super::ChunkDelta {
                        content: None,
                        reasoning: None,
                        reasoning_content: Some(String::new()),
                        tool_calls: Vec::new(),
                    },
                    finish_reason: None,
                }],
                usage: None,
            })
            .expect("empty reasoning chunk");
        events.extend(
            state
                .ingest_chunk(super::ChatCompletionChunk {
                    id: "chatcmpl_stream_empty_reasoning".to_string(),
                    model: None,
                    choices: vec![super::ChunkChoice {
                        delta: super::ChunkDelta {
                            content: None,
                            reasoning: None,
                            reasoning_content: None,
                            tool_calls: vec![super::DeltaToolCall {
                                index: 0,
                                id: Some("call_123".to_string()),
                                function: super::DeltaFunction {
                                    name: Some("glob_search".to_string()),
                                    arguments: Some("{\"pattern\":\"**/*skill*\"}".to_string()),
                                },
                            }],
                        },
                        finish_reason: Some("tool_calls".to_string()),
                    }],
                    usage: None,
                })
                .expect("tool chunk"),
        );

        assert!(matches!(events[0], StreamEvent::MessageStart(_)));
        assert!(matches!(
            events[1],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 0,
                content_block: OutputContentBlock::Thinking { .. },
            })
        ));
        assert!(matches!(
            events[2],
            StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
        ));
        assert!(matches!(
            events[3],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 2,
                content_block: OutputContentBlock::ToolUse { .. },
            })
        ));
    }

    #[test]
    fn responses_reasoning_summary_delta_emits_thinking_block_before_text() {
        let mut state = ResponsesStreamState::new("gpt-5.5".to_string());
        let mut events = state
            .ingest_frame(&ResponsesSseFrame {
                event_type: "response.created".to_string(),
                data: r#"{"id":"resp_1","model":"gpt-5.5"}"#.to_string(),
            })
            .expect("response created");

        events.extend(
            state
                .ingest_frame(&ResponsesSseFrame {
                    event_type: "response.reasoning_summary_text.delta".to_string(),
                    data: r#"{"delta":"considering"}"#.to_string(),
                })
                .expect("reasoning summary delta"),
        );
        events.extend(
            state
                .ingest_frame(&ResponsesSseFrame {
                    event_type: "response.reasoning_summary_text.done".to_string(),
                    data: "{}".to_string(),
                })
                .expect("reasoning summary done"),
        );
        events.extend(
            state
                .ingest_frame(&ResponsesSseFrame {
                    event_type: "response.output_text.delta".to_string(),
                    data: r#"{"delta":"answer"}"#.to_string(),
                })
                .expect("text delta"),
        );

        assert!(matches!(events[0], StreamEvent::MessageStart(_)));
        assert!(matches!(
            events[1],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 0,
                content_block: OutputContentBlock::Thinking { .. },
            })
        ));
        assert!(matches!(
            &events[2],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 0,
                delta: ContentBlockDelta::ThinkingDelta { thinking },
            }) if thinking == "considering"
        ));
        assert!(matches!(
            events[3],
            StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
        ));
        assert!(matches!(
            events[4],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 1,
                content_block: OutputContentBlock::Text { .. },
            })
        ));
        assert!(matches!(
            &events[5],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 1,
                delta: ContentBlockDelta::TextDelta { text },
            }) if text == "answer"
        ));
    }

    #[test]
    fn responses_reasoning_item_done_emits_signature_for_replay() {
        let mut state = ResponsesStreamState::new("gpt-5.5".to_string());
        let mut events = state
            .ingest_frame(&ResponsesSseFrame {
                event_type: "response.created".to_string(),
                data: r#"{"id":"resp_1","model":"gpt-5.5"}"#.to_string(),
            })
            .expect("response created");

        events.extend(
            state
                .ingest_frame(&ResponsesSseFrame {
                    event_type: "response.output_item.added".to_string(),
                    data: r#"{"output_index":0,"item":{"type":"reasoning","id":"rs_123","summary":[]}}"#
                        .to_string(),
                })
                .expect("reasoning item added"),
        );
        events.extend(
            state
                .ingest_frame(&ResponsesSseFrame {
                    event_type: "response.output_item.done".to_string(),
                    data: r#"{"output_index":0,"item":{"type":"reasoning","id":"rs_123","encrypted_content":"enc_123","summary":[{"type":"summary_text","text":"brief thought"}]}}"#
                        .to_string(),
                })
                .expect("reasoning item done"),
        );

        assert!(matches!(events[0], StreamEvent::MessageStart(_)));
        assert!(matches!(
            events[1],
            StreamEvent::ContentBlockStart(ContentBlockStartEvent {
                index: 0,
                content_block: OutputContentBlock::Thinking { .. },
            })
        ));
        assert!(matches!(
            &events[2],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 0,
                delta: ContentBlockDelta::ThinkingDelta { thinking },
            }) if thinking == "brief thought"
        ));
        assert!(matches!(
            &events[3],
            StreamEvent::ContentBlockDelta(ContentBlockDeltaEvent {
                index: 0,
                delta: ContentBlockDelta::SignatureDelta { signature },
            }) if signature.contains(r#""encrypted_content":"enc_123""#)
        ));
        assert!(matches!(
            events[4],
            StreamEvent::ContentBlockStop(ContentBlockStopEvent { index: 0 })
        ));
    }

    #[test]
    fn streaming_contentless_stop_and_usage_chunks_emit_no_message() {
        let mut state = ChatStreamState::new("gpt-5".to_string());
        let mut events = state
            .ingest_chunk(super::ChatCompletionChunk {
                id: "chatcmpl_empty".to_string(),
                model: Some("gpt-5".to_string()),
                choices: vec![super::ChunkChoice {
                    delta: super::ChunkDelta::default(),
                    finish_reason: Some("stop".to_string()),
                }],
                usage: None,
            })
            .expect("contentless stop chunk");
        events.extend(
            state
                .ingest_chunk(super::ChatCompletionChunk {
                    id: "chatcmpl_empty".to_string(),
                    model: None,
                    choices: Vec::new(),
                    usage: Some(super::OpenAiUsage {
                        prompt_tokens: 9,
                        completion_tokens: 0,
                        ..Default::default()
                    }),
                })
                .expect("usage-only chunk"),
        );
        events.extend(state.finish().expect("finish"));

        assert!(
            events.is_empty(),
            "contentless chunks should let the runtime fallback path handle the empty response"
        );
    }

    #[test]
    fn tool_schema_object_gets_strict_fields_for_responses_endpoint() {
        // OpenAI /responses endpoint rejects object schemas missing
        // "properties" and "additionalProperties". Verify normalize_object_schema
        // fills them in so the request shape is strict-validator-safe.
        use super::normalize_object_schema;

        // Bare object — no properties at all
        let mut schema = json!({"type": "object"});
        normalize_object_schema(&mut schema);
        assert_eq!(schema["properties"], json!({}));
        assert_eq!(schema["additionalProperties"], json!(false));

        // Nested object inside properties
        let mut schema2 = json!({
            "type": "object",
            "properties": {
                "location": {"type": "object", "properties": {"lat": {"type": "number"}}}
            }
        });
        normalize_object_schema(&mut schema2);
        assert_eq!(schema2["additionalProperties"], json!(false));
        assert_eq!(
            schema2["properties"]["location"]["additionalProperties"],
            json!(false)
        );

        // Existing properties/additionalProperties should not be overwritten
        let mut schema3 = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "additionalProperties": true
        });
        normalize_object_schema(&mut schema3);
        assert_eq!(
            schema3["additionalProperties"],
            json!(true),
            "must not overwrite existing"
        );
    }

    #[test]
    fn reasoning_effort_is_included_when_set() {
        let payload = build_chat_completion_request(
            &MessageRequest {
                model: "o4-mini".to_string(),
                max_tokens: 1024,
                messages: vec![InputMessage::user_text("think hard")],
                reasoning_effort: Some("high".to_string()),
                ..Default::default()
            },
            OpenAiCompatConfig::openai(),
        );
        assert_eq!(payload["reasoning_effort"], json!("high"));
    }

    #[test]
    fn responses_reasoning_effort_uses_reasoning_object() {
        let payload = build_responses_request(&MessageRequest {
            model: "gpt-5.5".to_string(),
            max_tokens: 1024,
            messages: vec![InputMessage::user_text("think hard")],
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        });

        assert_eq!(
            payload["reasoning"],
            json!({ "effort": "high", "summary": "auto" })
        );
        assert_eq!(payload["include"], json!(["reasoning.encrypted_content"]));
        assert!(payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_request_replays_reasoning_signature_before_tool_call() {
        let signature = json!({
            "type": "reasoning",
            "id": "rs_123",
            "encrypted_content": "enc_123",
            "summary": [{"type": "summary_text", "text": "brief thought"}],
        })
        .to_string();
        let payload = build_responses_request(&MessageRequest {
            model: "gpt-5.5".to_string(),
            max_tokens: 1024,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![
                    InputContentBlock::Thinking {
                        thinking: "brief thought".to_string(),
                        signature: Some(signature),
                    },
                    InputContentBlock::ToolUse {
                        id: "call_123".to_string(),
                        name: "noop".to_string(),
                        input: json!({}),
                        thought_signature: None,
                    },
                ],
            }],
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        });

        let input = payload["input"].as_array().expect("responses input");
        assert_eq!(input[0]["type"], json!("reasoning"));
        assert_eq!(input[0]["encrypted_content"], json!("enc_123"));
        assert_eq!(input[1]["type"], json!("function_call"));
        assert_eq!(input[1]["call_id"], json!("call_123"));
    }

    #[test]
    fn reasoning_effort_omitted_when_not_set() {
        let payload = build_chat_completion_request(
            &MessageRequest {
                model: "gpt-4o".to_string(),
                max_tokens: 64,
                messages: vec![InputMessage::user_text("hello")],
                ..Default::default()
            },
            OpenAiCompatConfig::openai(),
        );
        assert!(payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn openai_streaming_requests_include_usage_opt_in() {
        let payload = build_chat_completion_request(
            &MessageRequest {
                model: "gpt-5".to_string(),
                max_tokens: 64,
                messages: vec![InputMessage::user_text("hello")],
                system: None,
                tools: None,
                tool_choice: None,
                stream: true,
                ..Default::default()
            },
            OpenAiCompatConfig::openai(),
        );

        assert_eq!(payload["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn xai_streaming_requests_skip_openai_specific_usage_opt_in() {
        let payload = build_chat_completion_request(
            &MessageRequest {
                model: "grok-3".to_string(),
                max_tokens: 64,
                messages: vec![InputMessage::user_text("hello")],
                system: None,
                tools: None,
                tool_choice: None,
                stream: true,
                ..Default::default()
            },
            OpenAiCompatConfig::xai(),
        );

        assert!(payload.get("stream_options").is_none());
    }

    #[test]
    fn tool_choice_translation_supports_required_function() {
        assert_eq!(openai_tool_choice(&ToolChoice::Any), json!("required"));
        assert_eq!(
            openai_tool_choice(&ToolChoice::Tool {
                name: "weather".to_string(),
            }),
            json!({"type": "function", "function": {"name": "weather"}})
        );
    }

    #[test]
    fn parses_tool_arguments_fallback() {
        assert_eq!(
            parse_tool_arguments("{\"city\":\"Paris\"}"),
            json!({"city": "Paris"})
        );
        assert_eq!(parse_tool_arguments("not-json"), json!({"raw": "not-json"}));
    }

    #[test]
    fn missing_xai_api_key_is_provider_specific() {
        let _lock = env_lock();
        std::env::remove_var("XAI_API_KEY");
        let error = OpenAiCompatClient::from_env(OpenAiCompatConfig::xai())
            .expect_err("missing key should error");
        assert!(matches!(
            error,
            ApiError::MissingCredentials {
                provider: "xAI",
                ..
            }
        ));
    }

    #[test]
    fn endpoint_builder_accepts_base_urls_and_full_endpoints() {
        assert_eq!(
            chat_completions_endpoint("https://api.x.ai/v1"),
            "https://api.x.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_endpoint("https://api.x.ai/v1/"),
            "https://api.x.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_endpoint("https://api.x.ai/v1/chat/completions"),
            "https://api.x.ai/v1/chat/completions"
        );
    }

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .expect("env lock")
    }

    #[test]
    fn normalizes_stop_reasons() {
        assert_eq!(normalize_finish_reason("stop"), "end_turn");
        assert_eq!(normalize_finish_reason("tool_calls"), "tool_use");
    }

    #[test]
    fn tuning_params_included_in_payload_when_set() {
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 1024,
            messages: vec![],
            system: None,
            tools: None,
            tool_choice: None,
            stream: false,
            temperature: Some(0.7),
            top_p: Some(0.9),
            frequency_penalty: Some(0.5),
            presence_penalty: Some(0.3),
            stop: Some(vec!["\n".to_string()]),
            reasoning_effort: None,
            cache_hints: None,
            thinking_enabled: false,
            metadata: None,
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        assert_eq!(payload["temperature"], 0.7);
        assert_eq!(payload["top_p"], 0.9);
        assert_eq!(payload["frequency_penalty"], 0.5);
        assert_eq!(payload["presence_penalty"], 0.3);
        assert_eq!(payload["stop"], json!(["\n"]));
    }

    #[test]
    fn reasoning_model_strips_tuning_params() {
        let request = MessageRequest {
            model: "o1-mini".to_string(),
            max_tokens: 1024,
            messages: vec![],
            stream: false,
            temperature: Some(0.7),
            top_p: Some(0.9),
            frequency_penalty: Some(0.5),
            presence_penalty: Some(0.3),
            stop: Some(vec!["\n".to_string()]),
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        assert!(
            payload.get("temperature").is_none(),
            "reasoning model should strip temperature"
        );
        assert!(
            payload.get("top_p").is_none(),
            "reasoning model should strip top_p"
        );
        assert!(payload.get("frequency_penalty").is_none());
        assert!(payload.get("presence_penalty").is_none());
        // stop is safe for all providers
        assert_eq!(payload["stop"], json!(["\n"]));
    }

    #[test]
    fn grok_3_mini_is_reasoning_model() {
        assert!(is_reasoning_model("grok-3-mini"));
        assert!(is_reasoning_model("o1"));
        assert!(is_reasoning_model("o1-mini"));
        assert!(is_reasoning_model("o3-mini"));
        assert!(!is_reasoning_model("gpt-4o"));
        assert!(!is_reasoning_model("grok-3"));
        assert!(!is_reasoning_model("claude-sonnet-4-6"));
    }

    #[test]
    fn qwen_reasoning_variants_are_detected() {
        // QwQ reasoning model
        assert!(is_reasoning_model("qwen-qwq-32b"));
        assert!(is_reasoning_model("qwen/qwen-qwq-32b"));
        // Qwen3 thinking family
        assert!(is_reasoning_model("qwen3-30b-a3b-thinking"));
        assert!(is_reasoning_model("qwen/qwen3-30b-a3b-thinking"));
        // Bare qwq
        assert!(is_reasoning_model("qwq-plus"));
        // Regular Qwen models must NOT be classified as reasoning
        assert!(!is_reasoning_model("qwen-max"));
        assert!(!is_reasoning_model("qwen/qwen-plus"));
        assert!(!is_reasoning_model("qwen-turbo"));
    }

    #[test]
    fn tuning_params_omitted_from_payload_when_none() {
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 1024,
            messages: vec![],
            stream: false,
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        assert!(
            payload.get("temperature").is_none(),
            "temperature should be absent"
        );
        assert!(payload.get("top_p").is_none(), "top_p should be absent");
        assert!(payload.get("frequency_penalty").is_none());
        assert!(payload.get("presence_penalty").is_none());
        assert!(payload.get("stop").is_none());
    }

    #[test]
    fn gpt5_uses_max_completion_tokens_not_max_tokens() {
        // gpt-5* models require `max_completion_tokens`; legacy `max_tokens` causes
        // a request-validation failure. Verify the correct key is emitted.
        let request = MessageRequest {
            model: "gpt-5.2".to_string(),
            max_tokens: 512,
            messages: vec![],
            stream: false,
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        assert_eq!(
            payload["max_completion_tokens"],
            json!(512),
            "gpt-5.2 should emit max_completion_tokens"
        );
        assert!(
            payload.get("max_tokens").is_none(),
            "gpt-5.2 must not emit max_tokens"
        );
    }

    /// Regression test: some OpenAI-compatible providers emit `"tool_calls": null`
    /// in stream delta chunks instead of omitting the field or using `[]`.
    /// Before the fix this produced: `invalid type: null, expected a sequence`.
    #[test]
    fn delta_with_null_tool_calls_deserializes_as_empty_vec() {
        use super::deserialize_null_as_empty_vec;

        #[allow(dead_code)]
        #[derive(serde::Deserialize, Debug)]
        struct Delta {
            content: Option<String>,
            #[serde(default, deserialize_with = "deserialize_null_as_empty_vec")]
            tool_calls: Vec<super::DeltaToolCall>,
        }

        // Simulate the exact shape observed in the wild (gaebal-gajae repro 2026-04-09)
        let json = r#"{
            "content": "",
            "function_call": null,
            "refusal": null,
            "role": "assistant",
            "tool_calls": null
        }"#;
        let delta: Delta = serde_json::from_str(json)
            .expect("delta with tool_calls:null must deserialize without error");
        assert!(
            delta.tool_calls.is_empty(),
            "tool_calls:null must produce an empty vec, not an error"
        );
    }

    /// Regression: when building a multi-turn request where a prior assistant
    /// turn has no tool calls, the serialized assistant message must NOT include
    /// `tool_calls: []`. Some providers reject requests that carry an empty
    /// `tool_calls` array on assistant turns (gaebal-gajae repro 2026-04-09).
    #[test]
    fn assistant_message_without_tool_calls_omits_tool_calls_field() {
        use crate::types::{InputContentBlock, InputMessage};

        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![InputContentBlock::Text {
                    text: "Hello".to_string(),
                }],
            }],
            stream: false,
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        let messages = payload["messages"].as_array().unwrap();
        let assistant_msg = messages
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message must be present");
        assert!(
            assistant_msg.get("tool_calls").is_none(),
            "assistant message without tool calls must omit tool_calls field: {assistant_msg:?}"
        );
    }

    /// Regression: assistant messages WITH tool calls must still include
    /// the `tool_calls` array (normal multi-turn tool-use flow).
    #[test]
    fn assistant_message_with_tool_calls_includes_tool_calls_field() {
        use crate::types::{InputContentBlock, InputMessage};

        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![InputContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    input: serde_json::json!({"path": "/tmp/test"}),
                    thought_signature: None,
                }],
            }],
            stream: false,
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        let messages = payload["messages"].as_array().unwrap();
        let assistant_msg = messages
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message must be present");
        let tool_calls = assistant_msg
            .get("tool_calls")
            .expect("assistant message with tool calls must include tool_calls field");
        assert!(tool_calls.is_array());
        assert_eq!(tool_calls.as_array().unwrap().len(), 1);
    }

    /// Orphaned tool messages (no preceding assistant `tool_calls`) must be
    /// dropped by the request-builder sanitizer. Regression for the second
    /// layer of the tool-pairing invariant fix (gaebal-gajae 2026-04-10).
    #[test]
    fn sanitize_drops_orphaned_tool_messages() {
        use super::sanitize_tool_message_pairing;

        // Valid pair: assistant with tool_calls → tool result
        let valid = vec![
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "search", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "result"}),
        ];
        let out = sanitize_tool_message_pairing(valid);
        assert_eq!(out.len(), 2, "valid pair must be preserved");

        // Orphaned tool message: no preceding assistant tool_calls
        let orphaned = vec![
            json!({"role": "assistant", "content": "hi"}),
            json!({"role": "tool", "tool_call_id": "call_2", "content": "orphaned"}),
        ];
        let out = sanitize_tool_message_pairing(orphaned);
        assert_eq!(out.len(), 1, "orphaned tool message must be dropped");
        assert_eq!(out[0]["role"], json!("assistant"));

        // Mismatched tool_call_id
        let mismatched = vec![
            json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_3", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_WRONG", "content": "bad"}),
        ];
        let out = sanitize_tool_message_pairing(mismatched);
        assert_eq!(out.len(), 1, "tool message with wrong id must be dropped");

        // Two tool results both valid (same preceding assistant)
        let two_results = vec![
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_a", "type": "function", "function": {"name": "fa", "arguments": "{}"}},
                {"id": "call_b", "type": "function", "function": {"name": "fb", "arguments": "{}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "call_a", "content": "ra"}),
            json!({"role": "tool", "tool_call_id": "call_b", "content": "rb"}),
        ];
        let out = sanitize_tool_message_pairing(two_results);
        assert_eq!(out.len(), 3, "both valid tool results must be preserved");
    }

    #[test]
    fn non_gpt5_uses_max_tokens() {
        // Older OpenAI models expect `max_tokens`; verify gpt-4o is unaffected.
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 512,
            messages: vec![],
            stream: false,
            ..Default::default()
        };
        let payload = build_chat_completion_request(&request, OpenAiCompatConfig::openai());
        assert_eq!(payload["max_tokens"], json!(512));
        assert!(
            payload.get("max_completion_tokens").is_none(),
            "gpt-4o must not emit max_completion_tokens"
        );
    }

    // ============================================================================
    // US-009: kimi model compatibility tests
    // ============================================================================

    #[test]
    fn model_rejects_is_error_field_detects_kimi_models() {
        // kimi models (various formats) should be detected
        assert!(super::model_rejects_is_error_field("kimi-k2.5"));
        assert!(super::model_rejects_is_error_field("kimi-k1.5"));
        assert!(super::model_rejects_is_error_field("kimi-moonshot"));
        assert!(super::model_rejects_is_error_field("KIMI-K2.5")); // case insensitive
        assert!(super::model_rejects_is_error_field("dashscope/kimi-k2.5")); // with prefix
        assert!(super::model_rejects_is_error_field("moonshot/kimi-k2.5")); // different prefix

        // Non-kimi models should NOT be detected
        assert!(!super::model_rejects_is_error_field("gpt-4o"));
        assert!(!super::model_rejects_is_error_field("gpt-4"));
        assert!(!super::model_rejects_is_error_field("claude-sonnet-4-6"));
        assert!(!super::model_rejects_is_error_field("grok-3"));
        assert!(!super::model_rejects_is_error_field("grok-3-mini"));
        assert!(!super::model_rejects_is_error_field("xai/grok-3"));
        assert!(!super::model_rejects_is_error_field("qwen/qwen-plus"));
        assert!(!super::model_rejects_is_error_field("o1-mini"));
    }

    #[test]
    fn translate_message_includes_is_error_for_non_kimi_models() {
        use crate::types::{InputContentBlock, InputMessage, ToolResultContentBlock};

        // Test with gpt-4o (should include is_error)
        let message = InputMessage {
            role: "user".to_string(),
            content: vec![InputContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContentBlock::Text {
                    text: "Error occurred".to_string(),
                }],
                is_error: true,
            }],
        };

        let translated = super::translate_message(&message, "gpt-4o");
        assert_eq!(translated.len(), 1);
        let tool_msg = &translated[0];
        assert_eq!(tool_msg["role"], json!("tool"));
        assert_eq!(tool_msg["tool_call_id"], json!("call_1"));
        assert_eq!(tool_msg["content"], json!("Error occurred"));
        assert!(
            tool_msg.get("is_error").is_some(),
            "gpt-4o should include is_error field"
        );
        assert_eq!(tool_msg["is_error"], json!(true));

        // Test with grok-3 (should include is_error)
        let message2 = InputMessage {
            role: "user".to_string(),
            content: vec![InputContentBlock::ToolResult {
                tool_use_id: "call_2".to_string(),
                content: vec![ToolResultContentBlock::Text {
                    text: "Success".to_string(),
                }],
                is_error: false,
            }],
        };

        let translated2 = super::translate_message(&message2, "grok-3");
        assert!(
            translated2[0].get("is_error").is_some(),
            "grok-3 should include is_error field"
        );
        assert_eq!(translated2[0]["is_error"], json!(false));

        // Test with claude model (should include is_error)
        let translated3 = super::translate_message(&message, "claude-sonnet-4-6");
        assert!(
            translated3[0].get("is_error").is_some(),
            "claude should include is_error field"
        );
    }

    #[test]
    fn translate_message_excludes_is_error_for_kimi_models() {
        use crate::types::{InputContentBlock, InputMessage, ToolResultContentBlock};

        // Test with kimi-k2.5 (should EXCLUDE is_error)
        let message = InputMessage {
            role: "user".to_string(),
            content: vec![InputContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContentBlock::Text {
                    text: "Error occurred".to_string(),
                }],
                is_error: true,
            }],
        };

        let translated = super::translate_message(&message, "kimi-k2.5");
        assert_eq!(translated.len(), 1);
        let tool_msg = &translated[0];
        assert_eq!(tool_msg["role"], json!("tool"));
        assert_eq!(tool_msg["tool_call_id"], json!("call_1"));
        assert_eq!(tool_msg["content"], json!("Error occurred"));
        assert!(
            tool_msg.get("is_error").is_none(),
            "kimi-k2.5 must NOT include is_error field (would cause 400 Bad Request)"
        );

        // Test with kimi-k1.5
        let translated2 = super::translate_message(&message, "kimi-k1.5");
        assert!(
            translated2[0].get("is_error").is_none(),
            "kimi-k1.5 must NOT include is_error field"
        );

        // Test with dashscope/kimi-k2.5 (with provider prefix)
        let translated3 = super::translate_message(&message, "dashscope/kimi-k2.5");
        assert!(
            translated3[0].get("is_error").is_none(),
            "dashscope/kimi-k2.5 must NOT include is_error field"
        );
    }

    #[test]
    fn build_chat_completion_request_kimi_vs_non_kimi_tool_results() {
        use crate::types::{InputContentBlock, InputMessage, ToolResultContentBlock};

        // Helper to create a request with a tool result
        let make_request = |model: &str| MessageRequest {
            model: model.to_string(),
            max_tokens: 100,
            messages: vec![
                InputMessage {
                    role: "assistant".to_string(),
                    content: vec![InputContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "read_file".to_string(),
                        input: serde_json::json!({"path": "/tmp/test"}),
                        thought_signature: None,
                    }],
                },
                InputMessage {
                    role: "user".to_string(),
                    content: vec![InputContentBlock::ToolResult {
                        tool_use_id: "call_1".to_string(),
                        content: vec![ToolResultContentBlock::Text {
                            text: "file contents".to_string(),
                        }],
                        is_error: false,
                    }],
                },
            ],
            stream: false,
            ..Default::default()
        };

        // Non-kimi model: should have is_error field
        let request_gpt = make_request("gpt-4o");
        let payload_gpt = build_chat_completion_request(&request_gpt, OpenAiCompatConfig::openai());
        let messages_gpt = payload_gpt["messages"].as_array().unwrap();
        let tool_msg_gpt = messages_gpt.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(
            tool_msg_gpt.get("is_error").is_some(),
            "gpt-4o request should include is_error in tool result"
        );

        // kimi model: should NOT have is_error field
        let request_kimi = make_request("kimi-k2.5");
        let payload_kimi =
            build_chat_completion_request(&request_kimi, OpenAiCompatConfig::dashscope());
        let messages_kimi = payload_kimi["messages"].as_array().unwrap();
        let tool_msg_kimi = messages_kimi.iter().find(|m| m["role"] == "tool").unwrap();
        assert!(
            tool_msg_kimi.get("is_error").is_none(),
            "kimi-k2.5 request must NOT include is_error in tool result (would cause 400)"
        );

        // Verify both have the essential fields
        assert_eq!(tool_msg_gpt["tool_call_id"], json!("call_1"));
        assert_eq!(tool_msg_kimi["tool_call_id"], json!("call_1"));
        assert_eq!(tool_msg_gpt["content"], json!("file contents"));
        assert_eq!(tool_msg_kimi["content"], json!("file contents"));
    }

    // ============================================================================
    // US-021: Request body size pre-flight check tests
    // ============================================================================

    #[test]
    fn estimate_request_body_size_returns_reasonable_estimate() {
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage::user_text("Hello world".to_string())],
            stream: false,
            ..Default::default()
        };

        let size = super::estimate_request_body_size(&request, OpenAiCompatConfig::openai());
        // Should be non-zero and reasonable for a small request
        assert!(size > 0, "estimated size should be positive");
        assert!(size < 10_000, "small request should be under 10KB");
    }

    #[test]
    fn check_request_body_size_passes_for_small_requests() {
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage::user_text("Hello".to_string())],
            stream: false,
            ..Default::default()
        };

        // Should pass for all providers with a small request
        assert!(super::check_request_body_size(&request, OpenAiCompatConfig::openai()).is_ok());
        assert!(super::check_request_body_size(&request, OpenAiCompatConfig::xai()).is_ok());
        assert!(super::check_request_body_size(&request, OpenAiCompatConfig::dashscope()).is_ok());
    }

    #[test]
    fn check_request_body_size_fails_for_dashscope_when_exceeds_6mb() {
        // Create a request that exceeds DashScope's 6MB limit
        let large_content = "x".repeat(7_000_000); // 7MB of content
        let request = MessageRequest {
            model: "qwen-plus".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage::user_text(large_content)],
            stream: false,
            ..Default::default()
        };

        let result = super::check_request_body_size(&request, OpenAiCompatConfig::dashscope());
        assert!(result.is_err(), "should fail for 7MB request to DashScope");

        let err = result.unwrap_err();
        match err {
            crate::error::ApiError::RequestBodySizeExceeded {
                estimated_bytes,
                max_bytes,
                provider,
            } => {
                assert_eq!(provider, "DashScope");
                assert_eq!(max_bytes, 6_291_456); // 6MB limit
                assert!(estimated_bytes > max_bytes);
            }
            _ => panic!("expected RequestBodySizeExceeded error, got {err:?}"),
        }
    }

    #[test]
    fn check_request_body_size_allows_large_requests_for_openai() {
        // Create a request that exceeds DashScope's limit but is under OpenAI's 100MB limit
        let large_content = "x".repeat(10_000_000); // 10MB of content
        let request = MessageRequest {
            model: "gpt-4o".to_string(),
            max_tokens: 100,
            messages: vec![InputMessage::user_text(large_content)],
            stream: false,
            ..Default::default()
        };

        // Should pass for OpenAI (100MB limit)
        assert!(
            super::check_request_body_size(&request, OpenAiCompatConfig::openai()).is_ok(),
            "10MB request should pass for OpenAI's 100MB limit"
        );

        // Should fail for DashScope (6MB limit)
        assert!(
            super::check_request_body_size(&request, OpenAiCompatConfig::dashscope()).is_err(),
            "10MB request should fail for DashScope's 6MB limit"
        );
    }

    #[test]
    fn provider_specific_size_limits_are_correct() {
        assert_eq!(
            OpenAiCompatConfig::dashscope().max_request_body_bytes,
            6_291_456
        ); // 6MB
        assert_eq!(
            OpenAiCompatConfig::openai().max_request_body_bytes,
            104_857_600
        ); // 100MB
        assert_eq!(OpenAiCompatConfig::xai().max_request_body_bytes, 52_428_800);
        // 50MB
    }

    #[test]
    fn strip_routing_prefix_strips_kimi_provider_prefix() {
        // US-023: kimi prefix should be stripped for wire format
        assert_eq!(super::strip_routing_prefix("kimi/kimi-k2.5"), "kimi-k2.5");
        assert_eq!(super::strip_routing_prefix("kimi-k2.5"), "kimi-k2.5"); // no prefix, unchanged
        assert_eq!(super::strip_routing_prefix("kimi/kimi-k1.5"), "kimi-k1.5");
    }

    #[test]
    fn translate_message_assistant_with_tool_calls_uses_empty_string_for_content() {
        // When assistant message has tool_calls but no text, content should be ""
        // not null, for compatibility with providers like Gemini that fail on content: null
        use crate::types::InputContentBlock;

        let message = InputMessage {
            role: "assistant".to_string(),
            content: vec![InputContentBlock::ToolUse {
                id: "call_123".to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({"path": "/tmp/test"}),
                thought_signature: None,
            }],
        };

        let translated = super::translate_message(&message, "gpt-4o");
        assert_eq!(translated.len(), 1);
        let msg = &translated[0];
        assert_eq!(msg["role"], json!("assistant"));
        // Content should be empty string, not null
        assert_eq!(
            msg["content"],
            json!(""),
            "content should be empty string when tool_calls present"
        );
        assert!(msg.get("tool_calls").is_some());
        let tool_calls = msg["tool_calls"].as_array().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], json!("call_123"));
        assert_eq!(tool_calls[0]["function"]["name"], json!("read_file"));
    }

    #[test]
    fn translate_message_assistant_with_text_and_tool_calls_preserves_text() {
        // When assistant message has both text and tool_calls, content should be the text
        use crate::types::InputContentBlock;

        let message = InputMessage {
            role: "assistant".to_string(),
            content: vec![
                InputContentBlock::Text {
                    text: "Let me read that file".to_string(),
                },
                InputContentBlock::ToolUse {
                    id: "call_456".to_string(),
                    name: "read_file".to_string(),
                    input: serde_json::json!({"path": "/tmp/test"}),
                    thought_signature: None,
                },
            ],
        };

        let translated = super::translate_message(&message, "gemini-2.0-flash");
        assert_eq!(translated.len(), 1);
        let msg = &translated[0];
        assert_eq!(msg["role"], json!("assistant"));
        assert_eq!(msg["content"], json!("Let me read that file"));
        assert!(msg.get("tool_calls").is_some());
    }

    fn assistant_history_with_thinking_request(model: &str) -> MessageRequest {
        MessageRequest {
            model: model.to_string(),
            max_tokens: 100,
            messages: vec![InputMessage {
                role: "assistant".to_string(),
                content: vec![
                    InputContentBlock::Thinking {
                        thinking: "prior reasoning".to_string(),
                        signature: None,
                    },
                    InputContentBlock::Text {
                        text: "answer".to_string(),
                    },
                ],
            }],
            stream: false,
            ..Default::default()
        }
    }
}
