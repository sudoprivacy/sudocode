//! Unified HTTP transport layer — owns retry loop, observability, and lifecycle logging.
//!
//! All providers prepare `(url, headers, body)` and hand them to `HttpTransport::send_json`.
//! Provider-specific error parsing is injected via the `check_response` callback.

use std::future::Future;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use telemetry::{AnalyticsEvent, SessionTracer};

use crate::error::ApiError;
use crate::http_client::HttpClients;
use crate::request_scope::{RequestScope, TransportState};

/// Callback interface for surfacing HTTP retry attempts to the UI layer.
/// Implementors bridge the transport retry loop to spinners, progress bars,
/// or other visual indicators.
pub trait RetryNotifier: Send + Sync {
    fn on_retry(&self, attempt: u32, max_retries: u32, reason: &str);
    fn on_retry_end(&self);
}

const REQUEST_ID_HEADER: &str = "request-id";
const ALT_REQUEST_ID_HEADER: &str = "x-request-id";
const ONEAPI_REQUEST_ID_HEADER: &str = "x-oneapi-request-id";
const SESSION_ID_HEADER: &str = "X-Session-Id";
/// A gateway's per-client correlation id. Separate from the ids above because
/// it indexes a *different* ledger — see [`client_trace_from_headers`].
const CLIENT_REQUEST_ID_HEADER: &str = "x-client-request-id";

/// A socket error by itself is ambiguous after a write. Require the
/// connector phase as well, and exclude certificate and configuration errors.
fn transient_connect_failure(error: &reqwest::Error) -> bool {
    use std::io::ErrorKind;

    if !error.is_connect() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            // The TLS connector wraps its IO failure in io::Error::other.
            // Error::source skips the contained error itself, so follow get_ref.
            if io.kind() == ErrorKind::Other {
                source = io.get_ref().map(|inner| inner as &dyn std::error::Error);
                continue;
            }
            return matches!(
                io.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::NetworkDown
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
                    | ErrorKind::TimedOut
            );
        }
        source = cause.source();
    }
    error.is_timeout()
}

/// Result of a successful HTTP request with tracking information.
pub struct HttpRequestResult {
    /// The HTTP response.
    pub response: crate::RecordedResponse,
    /// Client-generated unique request ID for tracking.
    pub request_id: String,
    pub request_started_ms: u64,
    pub response_started_ms: u64,
    pub attempts: u32,
}

/// Returns the current timestamp in milliseconds since Unix epoch.
fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// RetryPolicy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl RetryPolicy {
    pub const DEFAULT: Self = Self {
        max_retries: 8,
        initial_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(128),
    };

    fn backoff_for_attempt(&self, attempt: u32) -> Result<Duration, ApiError> {
        let Some(multiplier) = 1_u32.checked_shl(attempt.saturating_sub(1)) else {
            return Err(ApiError::BackoffOverflow {
                attempt,
                base_delay: self.initial_backoff,
            });
        };
        Ok(self
            .initial_backoff
            .checked_mul(multiplier)
            .map_or(self.max_backoff, |delay| delay.min(self.max_backoff)))
    }

    pub(crate) fn cap_retry_after(&self, delay: Duration) -> Duration {
        delay.min(self.max_backoff)
    }

    /// Compute the next retry sleep for `attempt`, honoring a server-provided
    /// `Retry-After` delay when present. The base is the larger of the
    /// exponential backoff and the `Retry-After` value (capped at
    /// `max_backoff`), with additive jitter on top.
    pub(crate) fn delay_for_attempt(
        &self,
        attempt: u32,
        retry_after: Option<Duration>,
    ) -> Result<Duration, ApiError> {
        let backoff = self.backoff_for_attempt(attempt)?;
        let base = match retry_after {
            Some(requested) => backoff.max(self.cap_retry_after(requested)),
            None => backoff,
        };
        Ok(base + jitter_for_base(base))
    }
}

// ---------------------------------------------------------------------------
// HttpTransport
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct HttpTransport {
    clients: std::sync::Arc<HttpClients>,
    nexus: Option<crate::nexus_transport::NexusTransport>,
    session_tracer: Option<SessionTracer>,
    retry_notifier: Option<std::sync::Arc<dyn RetryNotifier>>,
}

/// Freeze response metadata before provider-specific validation consumes it.
struct ResponseStart {
    started_ms: u64,
    status: u16,
    headers: Map<String, Value>,
    is_streaming: bool,
}

impl ResponseStart {
    fn new(response: &reqwest::Response) -> Self {
        let started_ms = current_timestamp_ms();
        let status = response.status().as_u16();
        let headers = mask_response_headers(response.headers());
        let is_streaming = headers
            .get("content-type")
            .and_then(Value::as_str)
            .is_some_and(|value| value.contains("text/event-stream"));
        Self {
            started_ms,
            status,
            headers,
            is_streaming,
        }
    }
}

impl std::fmt::Debug for HttpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpTransport")
            .field("session_tracer", &self.session_tracer)
            .field("retry_notifier", &self.retry_notifier.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            clients: std::sync::Arc::new(HttpClients::from_env()),
            nexus: None,
            session_tracer: None,
            retry_notifier: None,
        }
    }

    pub(crate) fn add_session_header(
        &self,
        headers: &mut Vec<(String, String)>,
        request: &crate::MessageRequest,
    ) {
        if let Some(id) = self.session_header_value(request) {
            headers.push((SESSION_ID_HEADER.into(), id.to_owned()));
        }
    }

    /// Keep metadata selection in sync with whether this transport actually
    /// carries the explicit conversation header.
    pub(crate) fn session_header_value<'a>(
        &self,
        request: &'a crate::MessageRequest,
    ) -> Option<&'a str> {
        if self.nexus.is_some() {
            return None;
        }
        request.metadata.as_ref()?.gateway_session_id()
    }

    pub(crate) fn set_nexus_transport(
        &mut self,
        transport: crate::nexus_transport::NexusTransport,
    ) {
        self.nexus = Some(transport);
    }

    pub fn set_retry_notifier(&mut self, notifier: Option<std::sync::Arc<dyn RetryNotifier>>) {
        self.retry_notifier = notifier;
    }

    #[must_use]
    pub fn with_session_tracer(mut self, session_tracer: SessionTracer) -> Self {
        self.session_tracer = Some(session_tracer);
        self
    }

    pub fn set_session_tracer(&mut self, session_tracer: SessionTracer) {
        self.session_tracer = Some(session_tracer);
    }

    #[must_use]
    pub fn session_tracer(&self) -> Option<&SessionTracer> {
        self.session_tracer.as_ref()
    }

    /// Direct access to the inner `reqwest::Client` for OAuth token refresh
    /// and other operations that don't go through the standard retry path.
    #[must_use]
    pub fn raw(&self) -> &reqwest::Client {
        self.clients.regular()
    }

    pub fn record_analytics(&self, event: AnalyticsEvent) {
        if let Some(tracer) = &self.session_tracer {
            tracer.record_analytics(event);
        }
    }

    /// Send a JSON request with retry + full lifecycle logging.
    ///
    /// `check_response` is provider-specific error parsing (non-2xx → `ApiError`).
    /// The transport uses `error.is_retryable()` to decide whether to retry.
    /// Returns `HttpRequestResult` with the response and client-generated `request_id`.
    ///
    /// # Arguments
    /// * `trace_id` - Optional external trace ID for request tracking. If provided,
    ///   it will be used as the `request_id` and sent as `X-Request-ID` header.
    ///   This enables end-to-end tracing from `SudoWork` to `SudoRouter`.
    pub async fn send_json<F, Fut>(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        retry_policy: &RetryPolicy,
        check_response: F,
        trace_id: Option<&str>,
    ) -> Result<HttpRequestResult, ApiError>
    where
        F: Fn(reqwest::Response) -> Fut,
        Fut: Future<Output = Result<reqwest::Response, ApiError>>,
    {
        // The compaction orchestrator owns its single global retry budget.
        // Nested provider retries would resend the entire history invisibly.
        let single_attempt =
            runtime::compaction_scope::is_active() || crate::client::request_bound();
        let max_retries = if single_attempt {
            0
        } else {
            retry_policy.max_retries
        };
        let path = extract_path(url);
        let mut attempts = 0u32;
        let request_scope = RequestScope::current();
        let mut last_error: Option<ApiError>;

        // Use external trace_id if provided, otherwise generate a new request_id
        let request_id = trace_id.map_or_else(
            || format!("req_{}", uuid::Uuid::new_v4()),
            std::string::ToString::to_string,
        );

        loop {
            attempts += 1;
            let start_timestamp_ms = current_timestamp_ms();
            let attempt = telemetry::HttpRequestAttempt {
                request_id: &request_id,
                attempt: attempts,
                method: "POST",
                path: &path,
                start_timestamp_ms,
            };
            let observed_attempt = self.begin_request_attempt(
                request_scope.as_ref(),
                retry_policy,
                max_retries,
                attempt,
            )?;
            let attempt = telemetry::HttpRequestAttempt {
                attempt: observed_attempt,
                ..attempt
            };
            self.log_request_attempt(attempt, request_scope.as_ref(), url, headers, body);

            runtime::compaction_scope::reserve_request_attempt()
                .map_err(|error| ApiError::Configuration(error.to_string()))?;
            // Build and send request.
            let send_result = self
                .send_json_once(url, headers, body, &request_id, trace_id)
                .await;

            let checked = match send_result {
                Ok(response) => {
                    let response_start = ResponseStart::new(&response);
                    check_response(response)
                        .await
                        .map(|response| (response, response_start))
                }
                Err(error) => Err(error),
            };
            match checked {
                Ok((response, response_start)) => {
                    let response_started_ms = response_start.started_ms;
                    let response =
                        self.record_response_success(response, attempt, response_start, url, body);
                    return Ok(HttpRequestResult {
                        response,
                        request_id,
                        request_started_ms: start_timestamp_ms,
                        response_started_ms,
                        attempts: observed_attempt,
                    });
                }
                Err(error) => {
                    self.record_failure(attempt, &error);
                    // A spent pre-delivery window must not start another HTTP retry loop.
                    if matches!(error, ApiError::RetriesExhausted { .. })
                        || !error.is_retryable()
                        || attempts > max_retries.saturating_add(1)
                        || single_attempt
                    {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }

            if attempts > max_retries
                || request_scope
                    .as_ref()
                    .is_some_and(|scope| !scope.has_attempts_left())
            {
                break;
            }

            self.wait_before_retry(
                retry_policy,
                observed_attempt,
                max_retries,
                last_error.as_ref(),
            )
            .await?;
        }

        Err(ApiError::RetriesExhausted {
            attempts: request_scope
                .as_ref()
                .map_or(attempts, RequestScope::attempts),
            last_error: Box::new(last_error.expect("retry loop must capture an error")),
        })
    }

    async fn wait_before_retry(
        &self,
        retry_policy: &RetryPolicy,
        observed_attempt: u32,
        max_retries: u32,
        error: Option<&ApiError>,
    ) -> Result<(), ApiError> {
        let retry_after = error.and_then(ApiError::retry_after);
        let delay = retry_policy.delay_for_attempt(observed_attempt, retry_after)?;
        self.notify_retry(observed_attempt, max_retries, error);
        tokio::time::sleep(delay).await;
        if let Some(ref notifier) = self.retry_notifier {
            notifier.on_retry_end();
        }
        Ok(())
    }

    fn begin_request_attempt(
        &self,
        scope: Option<&RequestScope>,
        retry_policy: &RetryPolicy,
        max_retries: u32,
        attempt: telemetry::HttpRequestAttempt<'_>,
    ) -> Result<u32, ApiError> {
        if let Some(scope) = scope {
            scope.begin_attempt(
                RetryPolicy {
                    max_retries,
                    ..retry_policy.clone()
                },
                TransportState {
                    request_id: attempt.request_id.to_string(),
                    path: attempt.path.to_string(),
                    started_ms: attempt.start_timestamp_ms,
                    idle_timeout: self.clients.timeout.read_timeout,
                    tracer: self.session_tracer.clone(),
                    notifier: self.retry_notifier.clone(),
                },
            )
        } else {
            Ok(attempt.attempt)
        }
    }

    fn log_request_attempt(
        &self,
        attempt: telemetry::HttpRequestAttempt<'_>,
        scope: Option<&RequestScope>,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) {
        let Some(tracer) = &self.session_tracer else {
            return;
        };
        let mut attributes = Map::new();
        if let Some(initial) = scope
            .map(|scope| scope.initial_trace_request_id(attempt.request_id))
            .filter(|initial| *initial != attempt.request_id)
        {
            attributes.insert(
                "initial_request_id".into(),
                Value::String(initial.to_owned()),
            );
        }
        tracer.record_http_request_started(
            attempt.request_id,
            attempt.attempt,
            "POST",
            attempt.path,
            attributes,
        );
        if attempt.attempt == 1 {
            let mut logged_headers = telemetry::mask_sensitive_headers(headers);
            logged_headers.insert(
                "X-Request-ID".into(),
                Value::String(attempt.request_id.to_owned()),
            );
            tracer.record_http_request_debug(
                attempt.request_id,
                url,
                "POST",
                logged_headers,
                body.clone(),
            );
        }
    }

    async fn send_json_once(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
        request_id: &str,
        trace_id: Option<&str>,
    ) -> Result<reqwest::Response, ApiError> {
        if runtime::managed_dispatch::enabled() {
            runtime::managed_dispatch::send_model(url, headers, body)
                .await
                .map_err(ApiError::Configuration)
        } else if let Some(nexus) = &self.nexus {
            nexus.send(url, headers, body, request_id).await
        } else {
            let session = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(SESSION_ID_HEADER));
            let client = if session {
                self.clients.session().await?
            } else {
                self.clients.regular()
            };
            let mut builder = client.post(url);
            for (name, value) in headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            // Add X-Request-ID header for end-to-end tracing
            builder = builder.header("X-Request-ID", request_id);
            // Debug: print when trace_id is provided (from external source)
            if trace_id.is_some() {
                eprintln!("[TRACE-ID] Sending request with X-Request-ID: {request_id}");
            }
            let builder = builder.json(body);
            if session {
                if let Some(scope) = RequestScope::current() {
                    return self.connect_session(client, builder.build()?, &scope).await;
                }
            }
            builder.send().await.map_err(ApiError::from)
        }
    }

    /// Keep one serialized POST pending through a temporary connection outage.
    /// Once a server may have received it, only the normal HTTP budget applies.
    async fn connect_session(
        &self,
        client: &reqwest::Client,
        request: reqwest::Request,
        scope: &RequestScope,
    ) -> Result<reqwest::Response, ApiError> {
        use tokio::time::Instant;

        const MAX_RECONNECTS: u32 = 24;
        const WINDOW: Duration = Duration::from_mins(15);
        const MAX_BASE_DELAY: Duration = Duration::from_secs(30);

        let deadline = Instant::now() + WINDOW;
        let mut reconnects = 0;
        loop {
            // The body was built with .json(), so retries share its immutable bytes.
            let Some(pending) = request.try_clone() else {
                return Ok(client.execute(request).await?);
            };
            let error = match client.execute(pending).await {
                Ok(response) => return Ok(response),
                Err(error) if transient_connect_failure(&error) => error,
                Err(error) => return Err(error.into()),
            };
            let Some(policy) = scope.initial_connection_policy() else {
                return Err(error.into());
            };
            let exhausted = || ApiError::RetriesExhausted {
                attempts: reconnects + 1,
                last_error: Box::new(error.into()),
            };
            let base = policy
                .backoff_for_attempt(reconnects + 1)?
                .min(MAX_BASE_DELAY);
            let delay = base + jitter_for_base(base);
            if reconnects >= MAX_RECONNECTS || Instant::now() + delay >= deadline {
                return Err(exhausted());
            }
            if let Some(notifier) = &self.retry_notifier {
                notifier.on_retry(
                    reconnects + 1,
                    MAX_RECONNECTS,
                    "Waiting for network (request not sent)",
                );
            }
            tokio::time::sleep(delay).await;
            if let Some(notifier) = &self.retry_notifier {
                notifier.on_retry_end();
            }
            // The machine may have slept during backoff. Never time out an
            // established response just because the connection window elapsed.
            if Instant::now() >= deadline {
                return Err(exhausted());
            }
            reconnects += 1;
        }
    }

    fn record_response_success(
        &self,
        response: reqwest::Response,
        attempt: telemetry::HttpRequestAttempt<'_>,
        response_start: ResponseStart,
        url: &str,
        body: &Value,
    ) -> crate::RecordedResponse {
        // Log response debug after successful check
        // For streaming responses, body is consumed via SSE events
        if let Some(tracer) = &self.session_tracer {
            tracer.record_http_response_debug(
                attempt.request_id,
                response_start.status,
                response_start.headers,
                if response_start.is_streaming {
                    serde_json::json!({"streaming": true, "note": "Response body consumed via SSE events"})
                } else {
                    Value::Null
                },
            );
        }

        if let Some(tracer) = &self.session_tracer {
            tracer.record_http_request_succeeded(
                attempt,
                response_start.status,
                request_id_from_headers(response.headers()),
                Map::new(),
            );
        }
        let capture = self.capture_response(
            &response,
            attempt,
            url,
            body,
            response_start.is_streaming,
            response_start.status,
        );
        crate::RecordedResponse::new(response, capture)
    }

    fn capture_response(
        &self,
        response: &reqwest::Response,
        attempt: telemetry::HttpRequestAttempt<'_>,
        url: &str,
        body: &Value,
        is_streaming: bool,
        status: u16,
    ) -> Option<(SessionTracer, telemetry::ResponseCaptureMetadata)> {
        let tracer = self.session_tracer.as_ref()?;
        if !tracer.has_response_archive()
            || (!is_streaming
                && body.get("stream").and_then(Value::as_bool) != Some(true)
                && !url.contains(":streamGenerateContent"))
        {
            return None;
        }
        let endpoint = reqwest::Url::parse(url).ok().map_or_else(
            || "unknown".to_string(),
            |url| {
                format!("{}{}", url.host_str().unwrap_or(""), url.path())
                    .chars()
                    .take(512)
                    .collect()
            },
        );
        Some((
            tracer.clone(),
            telemetry::ResponseCaptureMetadata {
                request_id: attempt.request_id.to_string(),
                model: body
                    .get("model")
                    .and_then(Value::as_str)
                    .map(|v| v.chars().take(256).collect()),
                endpoint,
                status,
                content_type: response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .chars()
                    .take(128)
                    .collect(),
                provider_request_id: request_id_from_headers(response.headers())
                    .map(|v| v.chars().take(128).collect()),
                gateway_request_id: response
                    .headers()
                    .get(ONEAPI_REQUEST_ID_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.chars().take(128).collect()),
                started_at_ms: attempt.start_timestamp_ms,
            },
        ))
    }

    fn notify_retry(&self, attempt: u32, max_retries: u32, error: Option<&ApiError>) {
        // Surface retry attempts to the user so they know scode
        // isn't hung — it's waiting for the provider to recover.
        if let Some(error) = error {
            let reason = match error {
                ApiError::Api {
                    status, message, ..
                } => {
                    let msg = message.as_deref().unwrap_or("unknown error");
                    format!("{status}: {msg}")
                }
                other => format!("{other}"),
            };
            // Reported only through the notifier. A transport writing to
            // the terminal itself is the boundary leak the engine/renderer
            // split exists to remove: it lands wherever the cursor happens
            // to be, no renderer can style or suppress it, and — the reason
            // this comment exists — it silently stood in for the real
            // indicator once the notifier stopped being installed, which is
            // what let that regression go unnoticed.
            if let Some(ref notifier) = self.retry_notifier {
                notifier.on_retry(attempt, max_retries, &reason);
            }
        }
    }

    fn record_failure(&self, attempt: telemetry::HttpRequestAttempt<'_>, error: &ApiError) {
        if let Some(tracer) = &self.session_tracer {
            tracer.record_http_request_failed(
                attempt,
                error.to_string(),
                error.is_retryable(),
                Map::new(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Parse the `Retry-After` response header into a whole-second delay.
///
/// Per RFC 7231 the value is either a non-negative integer count of seconds
/// or an HTTP-date. The header being absent, unparseable, zero, or carrying
/// an HTTP-date already in the past yields `None`. The result is stored in
/// `ApiError::Api` as a `NonZeroU32` to keep that type compact.
#[must_use]
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<NonZeroU32> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let seconds = if let Ok(seconds) = raw.parse::<u64>() {
        seconds
    } else {
        let target = httpdate::parse_http_date(raw).ok()?;
        target.duration_since(SystemTime::now()).ok()?.as_secs()
    };
    NonZeroU32::new(u32::try_from(seconds).ok()?)
}

/// Mask sensitive response header values for debug capture logs.
fn mask_response_headers(headers: &reqwest::header::HeaderMap) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in headers {
        let key_str = key.to_string();
        let value_str = value.to_str().unwrap_or("").to_string();
        // Mask sensitive headers
        let lower = key_str.to_ascii_lowercase();
        let masked = if lower == "set-cookie" || lower.contains("auth") {
            "... (hidden)".to_string()
        } else {
            value_str
        };
        map.insert(key_str, Value::String(masked));
    }
    map
}

/// Extract the URL path for logging
/// (e.g., `"https://api.anthropic.com/v1/messages"` → `"/v1/messages"`).
fn extract_path(url: &str) -> String {
    if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        if let Some(slash_pos) = rest.find('/') {
            return rest[slash_pos..].to_string();
        }
    }
    url.to_string()
}

/// Extract request ID from response headers.
/// Checks multiple header names in order of preference:
/// 1. `request-id` (Anthropic standard)
/// 2. `x-request-id` (Common alternative)
/// 3. `x-oneapi-request-id` (`OneAPI` gateways)
pub fn request_id_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(REQUEST_ID_HEADER)
        .or_else(|| headers.get(ALT_REQUEST_ID_HEADER))
        .or_else(|| headers.get(ONEAPI_REQUEST_ID_HEADER))
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

/// The correlation id a gateway hands its client, if there is one.
///
/// Deliberately not folded into [`request_id_from_headers`], which returns the
/// first id that identifies the request *to the provider*. These two answer
/// different questions and land in different ledgers:
///
/// - `x-oneapi-request-id` keys the gateway's own request log — which upstream
///   channel served the call, and what it cost.
/// - `x-client-request-id` is what a pooling gateway *behind* that one records
///   against the account it selected. It is therefore the only value that can
///   answer "which upstream account served this session's turn", which is the
///   question behind every cache-break investigation: a cold prefix and an
///   account change are indistinguishable from the client side without it.
///
/// Returns `None` when talking straight to a provider, which is correct — there
/// is no gateway to correlate with.
#[must_use]
pub fn gateway_trace_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get(CLIENT_REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

// ---------------------------------------------------------------------------
// Jitter — extracted from duplicated code in anthropic.rs & openai_compat.rs
// ---------------------------------------------------------------------------

/// Process-wide counter that guarantees distinct jitter samples even when
/// the system clock resolution is coarser than consecutive retry sleeps.
static JITTER_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns a random additive jitter in `[0, base]` to decorrelate retries
/// from multiple concurrent clients. Entropy is drawn from the nanosecond
/// wall clock mixed with a monotonic counter and run through a splitmix64
/// finalizer; adequate for retry jitter (no cryptographic requirement).
fn jitter_for_base(base: Duration) -> Duration {
    let base_nanos = u64::try_from(base.as_nanos()).unwrap_or(u64::MAX);
    if base_nanos == 0 {
        return Duration::ZERO;
    }
    let raw_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        });
    let tick = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut mixed = raw_nanos
        .wrapping_add(tick)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^= mixed >> 31;
    let jitter_nanos = mixed % base_nanos.saturating_add(1);
    Duration::from_nanos(jitter_nanos)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_default_has_expected_values() {
        let policy = RetryPolicy::DEFAULT;
        assert_eq!(policy.max_retries, 8);
        assert_eq!(policy.initial_backoff, Duration::from_secs(1));
        assert_eq!(policy.max_backoff, Duration::from_secs(128));
    }

    #[test]
    fn backoff_doubles_each_attempt_up_to_max() {
        let policy = RetryPolicy {
            max_retries: 10,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(128),
        };
        assert_eq!(
            policy.backoff_for_attempt(1).unwrap(),
            Duration::from_secs(1)
        );
        assert_eq!(
            policy.backoff_for_attempt(2).unwrap(),
            Duration::from_secs(2)
        );
        assert_eq!(
            policy.backoff_for_attempt(3).unwrap(),
            Duration::from_secs(4)
        );
        assert_eq!(
            policy.backoff_for_attempt(8).unwrap(),
            Duration::from_secs(128)
        );
        // Attempt 9 would be 256s but is clamped to max.
        assert_eq!(
            policy.backoff_for_attempt(9).unwrap(),
            Duration::from_secs(128)
        );
    }

    #[test]
    fn jittered_backoff_is_bounded() {
        let policy = RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(10),
        };
        for attempt in 1..=3 {
            let base = policy.backoff_for_attempt(attempt).unwrap();
            let jittered = policy.delay_for_attempt(attempt, None).unwrap();
            // jitter in [0, base], so jittered in [base, 2*base].
            assert!(jittered >= base, "jittered must be >= base");
            assert!(jittered <= base * 2, "jittered must be <= 2*base");
        }
    }

    #[test]
    fn delay_for_attempt_honors_retry_after_when_larger_than_backoff() {
        let policy = RetryPolicy {
            max_retries: 8,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_secs(128),
        };
        let retry_after = Duration::from_secs(30);
        let delay = policy.delay_for_attempt(1, Some(retry_after)).unwrap();
        assert!(delay >= retry_after, "delay must not undercut Retry-After");
        assert!(
            delay <= retry_after * 2,
            "delay must stay within base + jitter"
        );
    }

    #[test]
    fn delay_for_attempt_keeps_backoff_when_retry_after_is_smaller() {
        let policy = RetryPolicy {
            max_retries: 8,
            initial_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(128),
        };
        let backoff = policy.backoff_for_attempt(1).unwrap();
        let delay = policy
            .delay_for_attempt(1, Some(Duration::from_secs(1)))
            .unwrap();
        assert!(
            delay >= backoff,
            "delay must not undercut exponential backoff"
        );
        assert!(delay <= backoff * 2, "delay must stay within base + jitter");
    }

    #[test]
    fn delay_for_attempt_caps_retry_after_at_max_backoff() {
        let policy = RetryPolicy {
            max_retries: 8,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_secs(128),
        };
        let delay = policy
            .delay_for_attempt(1, Some(Duration::from_secs(5_000)))
            .unwrap();
        // Base is capped at max_backoff (128s); jitter adds at most another base.
        assert!(delay >= Duration::from_secs(128), "base must reach the cap");
        assert!(
            delay <= Duration::from_secs(256),
            "delay must not exceed 2x cap"
        );
    }

    fn retry_after_header_map(value: &str) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, value.parse().unwrap());
        headers
    }

    #[test]
    fn parse_retry_after_reads_integer_seconds() {
        assert_eq!(
            parse_retry_after(&retry_after_header_map("60")),
            NonZeroU32::new(60)
        );
    }

    #[test]
    fn parse_retry_after_reads_future_http_date() {
        let future = SystemTime::now() + Duration::from_secs(125);
        let formatted = httpdate::fmt_http_date(future);
        let parsed = parse_retry_after(&retry_after_header_map(&formatted))
            .expect("future date parses")
            .get();
        // Allow for sub-second truncation and test execution time.
        assert!(parsed <= 125);
        assert!(parsed >= 115);
    }

    #[test]
    fn parse_retry_after_past_http_date_yields_none() {
        assert_eq!(
            parse_retry_after(&retry_after_header_map("Thu, 01 Jan 2015 00:00:00 GMT")),
            None
        );
    }

    #[test]
    fn parse_retry_after_missing_header_yields_none() {
        assert_eq!(parse_retry_after(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn parse_retry_after_garbage_yields_none() {
        assert_eq!(
            parse_retry_after(&retry_after_header_map("not-a-delay")),
            None
        );
    }

    #[test]
    fn extract_path_from_https_url() {
        assert_eq!(
            extract_path("https://api.anthropic.com/v1/messages"),
            "/v1/messages"
        );
    }

    #[test]
    fn extract_path_from_http_url() {
        assert_eq!(
            extract_path("http://127.0.0.1:8080/v1/chat/completions"),
            "/v1/chat/completions"
        );
    }

    #[test]
    fn extract_path_without_scheme_returns_input() {
        assert_eq!(extract_path("/v1/messages"), "/v1/messages");
    }
}
