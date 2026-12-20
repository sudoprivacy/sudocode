use std::env::VarError;
use std::fmt::{Display, Formatter};
use std::num::NonZeroU32;
use std::time::Duration;

/// Shared wire error for Anthropic and OpenAI-compatible responses.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct ProviderErrorEnvelope {
    pub error: ProviderErrorBody,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct ProviderErrorBody {
    #[serde(rename = "type")]
    error_type: Option<String>,
    #[serde(default)]
    code: serde_json::Value,
    pub message: Option<String>,
}

impl ProviderErrorBody {
    /// A specific string code takes precedence over a broad error category.
    /// Numeric codes remain HTTP wrapper statuses, not semantic error kinds.
    pub fn kind(&self) -> Option<String> {
        self.code
            .as_str()
            .filter(|code| !code.is_empty())
            .or(self.error_type.as_deref())
            .map(str::to_owned)
    }

    pub fn kind_from_json(error: &serde_json::Value) -> Option<String> {
        serde_json::from_value::<Self>(error.clone()).ok()?.kind()
    }
}

const GENERIC_FATAL_WRAPPER_MARKERS: &[&str] = &[
    "something went wrong while processing your request",
    "please try again, or use /new to start a fresh session",
];

const CONTEXT_WINDOW_ERROR_MARKERS: &[&str] = &[
    "maximum context length",
    "maximum prompt length",
    "context window",
    "context length",
    "too many tokens",
    "prompt is too long",
    "input is too long",
    "input tokens exceed",
    "configured limit",
    "messages resulted in",
    "completion tokens",
    "prompt tokens",
    "request is too large",
    // Anthropic, when `input + max_tokens` overflows the window: "input
    // length and `max_tokens` exceed context limit: N + M > W". With a 200K
    // model and 64K max_tokens that fires at 136K of input, long before
    // "prompt is too long" (input alone over the window), so it is the
    // overflow a long agentic session actually gets. None of the markers
    // above match it.
    "context limit",
];

#[derive(Debug)]
pub enum ApiError {
    ToolCallingUnsupported {
        model: String,
    },
    MissingCredentials {
        provider: &'static str,
        env_vars: &'static [&'static str],
        /// Optional, runtime-computed hint appended to the error Display
        /// output. Populated when the provider resolver can infer what the
        /// user probably intended (e.g. an `OpenAI` key is set but Anthropic
        /// was selected because no Anthropic credentials exist).
        hint: Option<String>,
    },
    ContextWindowExceeded {
        model: String,
        estimated_input_tokens: u32,
        requested_output_tokens: u32,
        estimated_total_tokens: u32,
        context_window_tokens: u32,
    },
    ExpiredOAuthToken,
    Auth(String),
    InvalidApiKeyEnv(VarError),
    Http(reqwest::Error),
    Io(std::io::Error),
    Json {
        provider: String,
        model: String,
        body_snippet: String,
        source: serde_json::Error,
    },
    /// A provider explicitly declined the request, including HTTP 200 refusals.
    /// Preserve usage for accounting, but never retry or accept partial output.
    ProviderRefusal {
        provider: String,
        model: String,
        category: Option<String>,
        explanation: Option<String>,
        usage: Option<Box<crate::types::Usage>>,
    },
    Api {
        status: reqwest::StatusCode,
        error_type: Option<String>,
        message: Option<String>,
        request_id: Option<String>,
        body: String,
        retryable: bool,
        /// Suggested user action based on error type (e.g., "Reduce prompt size" for 413)
        suggested_action: Option<String>,
        /// Whole seconds parsed from the `Retry-After` response header, when
        /// present. Stored as `NonZeroU32` (not `Duration`) to keep `ApiError`
        /// compact; the retry loop honors this over plain exponential backoff.
        retry_after: Option<NonZeroU32>,
    },
    RetriesExhausted {
        attempts: u32,
        last_error: Box<ApiError>,
    },
    /// Idle waiting for provider events; heartbeat bytes are not progress.
    StreamStalled {
        provider: String,
        model: String,
        idle_timeout: Duration,
        request_id: Option<String>,
    },
    /// Once events have escaped, automatic replay could repeat user-visible
    /// output, usage or tool execution. Preserve the underlying failure; the
    /// conversation continues from its saved partial state instead.
    PartialStream {
        source: Box<ApiError>,
        request_id: Option<String>,
        retry_after: Option<Duration>,
    },
    RequestAttemptsExhausted {
        attempts: u32,
    },
    InvalidSseFrame(&'static str),
    /// The response stream ended in the middle of an SSE frame — the trailing
    /// bytes are a partial `data:` payload that cannot be parsed. This is a
    /// transport truncation (dropped connection, a proxy cutting the stream),
    /// not a malformed payload from the model, so it is retryable and must not
    /// be reported as a JSON parse failure "for model X" (which misleads the
    /// user into blaming the model). `body_snippet` carries the leading bytes
    /// of the unparseable tail for diagnosis.
    IncompleteStream {
        provider: String,
        model: String,
        body_snippet: String,
    },
    BackoffOverflow {
        attempt: u32,
        base_delay: Duration,
    },
    RequestBodySizeExceeded {
        estimated_bytes: usize,
        max_bytes: usize,
        provider: &'static str,
    },
    /// Config-driven provider resolution error (e.g. missing model alias,
    /// unavailable auth mode, missing credential in sudocode.json).
    Configuration(String),
}

/// Internal classification used by [`ApiError::categorize`] to share
/// exhaustive match arms across predicate methods without repeating every
/// variant in every method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorCategory {
    /// `Http`, `Api`, or `RetriesExhausted` — callers inspect these directly.
    Structured,
    /// `IncompleteStream`, `InvalidSseFrame`, `BackoffOverflow`.
    Transport,
    /// `MissingCredentials`, `ExpiredOAuthToken`, `Auth`.
    Auth,
    /// `ContextWindowExceeded`.
    ContextWindow,
    /// `RequestBodySizeExceeded`.
    RequestSize,
    /// `InvalidApiKeyEnv`, `Io`, `Json`.
    RuntimeIo,
    /// `Configuration`.
    Configuration,
}

/// The behavior axis: **who can act** on this error. Every layer that decides
/// what to do with a failure — retry it, hand it back to the model, surface it
/// to the user, or give up — should branch on this, not re-derive the decision
/// by string-matching messages.
///
/// This is deliberately orthogonal to [`ErrorCategory`]/`safe_failure_class`,
/// which is the *analytics* axis (telemetry buckets). Two axes, two concerns
/// (SRP): the same error can be `Transport` here and `provider_transport`
/// there without either owning the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    /// The transport layer can fix it by trying again: rate limits, 5xx,
    /// gateway timeouts, dropped connections, truncated streams. Handled by the
    /// shared retry loop; `is_retryable()` is exactly `action() == Transport`.
    Transport,
    /// The model can fix it by revising what it sent: a context-window overflow
    /// (the runtime compacts and retries) or a request the model constructed
    /// badly. Fed back into the turn rather than surfaced.
    ///
    /// NOTE: context-window is `Model` only while compaction budget remains;
    /// once exhausted it becomes `Human`. That state-dependent transition lives
    /// in the runtime (compaction budget), not in this pure classifier — see
    /// the taxonomy doc §4 / refactor Phase 3.
    Model,
    /// Only a human can fix it: missing/invalid credentials, configuration
    /// errors, a request too large to ever fit. Surface and pause.
    Human,
    /// Nobody can fix it by retrying or revising: a malformed server response,
    /// an unrecoverable local I/O or parse failure. Surface as terminal.
    Fatal,
}

/// Body decoding can wrap a lost connection without being a malformed payload.
fn is_retryable_http_failure(error: &reqwest::Error) -> bool {
    if error.is_connect() || error.is_timeout() || error.is_request() {
        return true;
    }
    let mut cause = std::error::Error::source(error);
    while let Some(error) = cause {
        if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            )
        }) || error
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_incomplete_message)
        {
            return true;
        }
        cause = error.source();
    }
    false
}

impl ApiError {
    /// The behavior axis — **who can act** on this error. Single source of
    /// truth for retry-vs-revisit-vs-surface-vs-abort decisions.
    ///
    /// `#[inline]` and only reached on the error path, so it costs nothing on
    /// the success path.
    #[inline]
    #[must_use]
    pub fn action(&self) -> ErrorAction {
        match self {
            // A structured missing-model response requires a route/config fix,
            // even when the gateway wraps it in a transient HTTP status.
            Self::Api { error_type, .. } if error_type.as_deref() == Some("model_not_found") => {
                ErrorAction::Human
            }
            // Transport: the shared retry loop can recover these.
            Self::Http(error) if is_retryable_http_failure(error) => ErrorAction::Transport,
            Self::IncompleteStream { .. }
            | Self::StreamStalled { .. }
            | Self::RequestAttemptsExhausted { .. } => ErrorAction::Transport,
            Self::Api { retryable, .. } if *retryable => ErrorAction::Transport,
            Self::RetriesExhausted { last_error, .. } => last_error.action(),

            // Model: the model's context overflowed (runtime compacts + retries)
            // or the model constructed a request that does not fit the window.
            Self::ContextWindowExceeded { .. } => ErrorAction::Model,
            Self::Api { status, body, .. }
                if status.as_u16() == 400 && looks_like_context_window_error(body) =>
            {
                ErrorAction::Model
            }

            // Human: only a person can supply credentials / fix config / shrink
            // a request that is too large to ever fit.
            Self::PartialStream { .. }
            | Self::MissingCredentials { .. }
            | Self::ExpiredOAuthToken
            | Self::Auth(_)
            | Self::InvalidApiKeyEnv(_)
            | Self::Configuration(_)
            | Self::ToolCallingUnsupported { .. }
            | Self::RequestBodySizeExceeded { .. } => ErrorAction::Human,
            Self::Api { status, .. } if matches!(status.as_u16(), 401 | 403 | 413) => {
                ErrorAction::Human
            }

            // Fatal: nobody can fix a malformed server response, a bad local
            // parse, or a non-retryable provider error.
            Self::Http(_)
            | Self::Io(_)
            | Self::Json { .. }
            | Self::InvalidSseFrame(_)
            | Self::BackoffOverflow { .. }
            | Self::ProviderRefusal { .. }
            | Self::Api { .. } => ErrorAction::Fatal,
        }
    }

    #[must_use]
    pub const fn missing_credentials(
        provider: &'static str,
        env_vars: &'static [&'static str],
    ) -> Self {
        Self::MissingCredentials {
            provider,
            env_vars,
            hint: None,
        }
    }

    /// Build a `MissingCredentials` error carrying an extra, runtime-computed
    /// hint string that the Display impl appends after the canonical "missing
    /// <provider> credentials" message. Used by the provider resolver to
    /// suggest the likely fix when the user has credentials for a different
    /// provider already in the environment.
    #[must_use]
    pub fn missing_credentials_with_hint(
        provider: &'static str,
        env_vars: &'static [&'static str],
        hint: impl Into<String>,
    ) -> Self {
        Self::MissingCredentials {
            provider,
            env_vars,
            hint: Some(hint.into()),
        }
    }

    /// Build a `Self::Json` enriched with the provider name, the model that
    /// was requested, and the first 200 characters of the raw response body so
    /// that callers can diagnose deserialization failures without re-running
    /// the request.
    #[must_use]
    pub fn json_deserialize(
        provider: impl Into<String>,
        model: impl Into<String>,
        body: &str,
        source: serde_json::Error,
    ) -> Self {
        Self::Json {
            provider: provider.into(),
            model: model.into(),
            body_snippet: truncate_body_snippet(body, 200),
            source,
        }
    }

    /// Build an [`ApiError::IncompleteStream`] from the unparseable trailing
    /// bytes of a truncated SSE stream.
    #[must_use]
    pub fn incomplete_stream(
        provider: impl Into<String>,
        model: impl Into<String>,
        body: &str,
    ) -> Self {
        Self::IncompleteStream {
            provider: provider.into(),
            model: model.into(),
            body_snippet: truncate_body_snippet(body, 200),
        }
    }

    /// Internal classification used to share exhaustive match arms across the
    /// several boolean/option predicate methods below. Each method still has
    /// its own `match self` at the top for variants that carry data (e.g.
    /// `Api` for retryability and failure class, `Http` for retryability) —
    /// those branches return before `categorize()` is ever called. The helper
    /// is #[inline] so the compiler can constant-fold it into each call site.
    #[inline]
    fn categorize(&self) -> ErrorCategory {
        match self {
            // These carry data needed by each predicate method; callers
            // short-circuit before reaching categorize().
            Self::Http(_)
            | Self::Api { .. }
            | Self::RetriesExhausted { .. }
            | Self::ProviderRefusal { .. } => ErrorCategory::Structured,
            // Transport failures: retryable, safe_failure_class = "provider_transport".
            Self::IncompleteStream { .. }
            | Self::StreamStalled { .. }
            | Self::PartialStream { .. }
            | Self::RequestAttemptsExhausted { .. }
            | Self::InvalidSseFrame(_)
            | Self::BackoffOverflow { .. } => ErrorCategory::Transport,
            // Credential / auth errors: safe_failure_class = "provider_auth".
            Self::MissingCredentials { .. } | Self::ExpiredOAuthToken | Self::Auth(_) => {
                ErrorCategory::Auth
            }
            // Context-window hard stop.
            Self::ContextWindowExceeded { .. } => ErrorCategory::ContextWindow,
            // Request too large.
            Self::RequestBodySizeExceeded { .. } => ErrorCategory::RequestSize,
            // Local I/O or JSON parse failures.
            Self::InvalidApiKeyEnv(_) | Self::Io(_) | Self::Json { .. } => ErrorCategory::RuntimeIo,
            // Config-driven resolution errors.
            Self::Configuration(_) | Self::ToolCallingUnsupported { .. } => {
                ErrorCategory::Configuration
            }
        }
    }

    #[must_use]
    pub fn is_retryable(&self) -> bool {
        // The transport layer is exactly the set the retry loop can recover.
        // Single source: the `ErrorAction` behavior axis.
        self.action() == ErrorAction::Transport
    }

    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::Api { request_id, .. }
            | Self::StreamStalled { request_id, .. }
            | Self::PartialStream { request_id, .. } => request_id.as_deref(),
            Self::RetriesExhausted { last_error, .. } => last_error.request_id(),
            _ => None,
        }
    }

    /// Delay requested by the server via the `Retry-After` header, if any.
    /// The HTTP transport retry loop uses this as a lower bound on the next
    /// backoff sleep.
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Api { retry_after, .. } => {
                retry_after.map(|secs| Duration::from_secs(u64::from(secs.get())))
            }
            Self::RetriesExhausted { last_error, .. } => last_error.retry_after(),
            Self::PartialStream { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    #[must_use]
    pub fn safe_failure_class(&self) -> &'static str {
        match self {
            Self::ToolCallingUnsupported { .. } => "unsupported_model_capability",
            Self::ProviderRefusal { .. } => "provider_refusal",
            Self::RetriesExhausted { .. } if self.is_context_window_failure() => "context_window",
            Self::RetriesExhausted { .. } if self.is_generic_fatal_wrapper() => {
                "provider_retry_exhausted"
            }
            Self::RetriesExhausted { last_error, .. } => last_error.safe_failure_class(),
            Self::MissingCredentials { .. }
            | Self::ExpiredOAuthToken
            | Self::Auth(_)
            | Self::Configuration(_) => "provider_auth",
            Self::Api { status, .. } if matches!(status.as_u16(), 401 | 403) => "provider_auth",
            Self::ContextWindowExceeded { .. } => "context_window",
            Self::Api { .. } if self.is_context_window_failure() => "context_window",
            Self::Api { status, .. } if status.as_u16() == 429 => "provider_rate_limit",
            Self::Api { .. } if self.is_generic_fatal_wrapper() => "provider_internal",
            Self::Api { .. } => "provider_error",
            // Collapse remaining variants through categorize() so adding a new
            // ApiError variant only requires updating categorize().
            _ => match self.categorize() {
                ErrorCategory::Transport => "provider_transport",
                ErrorCategory::Auth | ErrorCategory::Configuration => "provider_auth",
                ErrorCategory::ContextWindow => "context_window",
                ErrorCategory::RequestSize => "request_size",
                ErrorCategory::RuntimeIo => "runtime_io",
                // Structured (Http/Api/RetriesExhausted) already handled above.
                ErrorCategory::Structured => "provider_error",
            },
        }
    }

    #[must_use]
    pub fn is_generic_fatal_wrapper(&self) -> bool {
        match self {
            Self::Api { message, body, .. } => {
                message
                    .as_deref()
                    .is_some_and(looks_like_generic_fatal_wrapper)
                    || looks_like_generic_fatal_wrapper(body)
            }
            Self::RetriesExhausted { last_error, .. } => last_error.is_generic_fatal_wrapper(),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_context_window_failure(&self) -> bool {
        match self {
            Self::ContextWindowExceeded { .. } => true,
            Self::Api {
                status,
                message,
                body,
                ..
            } => {
                matches!(status.as_u16(), 400 | 413 | 422)
                    && (message
                        .as_deref()
                        .is_some_and(looks_like_context_window_error)
                        || looks_like_context_window_error(body))
            }
            Self::RetriesExhausted { last_error, .. } => last_error.is_context_window_failure(),
            _ => false,
        }
    }

    /// A transport failure after provider events had already been delivered.
    #[must_use]
    pub fn is_interrupted_stream(&self) -> bool {
        matches!(self, Self::PartialStream { .. })
    }

    /// Only explicit pre-stream signature failures permit discarding thinking.
    /// `PartialStream` deliberately does not recurse: replay could repeat effects.
    #[must_use]
    pub fn is_thinking_replay_rejected(&self) -> bool {
        match self {
            Self::Api {
                status, message, ..
            } if status.as_u16() == 400 => {
                let text = message.as_deref().unwrap_or_default().to_ascii_lowercase();
                let normalized = text.replace(['`', '\'', '"'], "");
                (normalized.contains("invalid signature") && normalized.contains("thinking"))
                    || (normalized.contains("invalid data")
                        && normalized.contains("redacted_thinking"))
                    || (normalized.contains("thinking.signature")
                        && normalized.contains("field required"))
            }
            Self::RetriesExhausted { last_error, .. } => last_error.is_thinking_replay_rejected(),
            _ => false,
        }
    }
}

impl Display for ApiError {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCredentials {
                provider,
                env_vars,
                hint,
            } => {
                write!(
                    f,
                    "missing {provider} credentials; export {} before calling the {provider} API",
                    env_vars.join(" or ")
                )?;
                if cfg!(target_os = "windows") {
                    if let Some(primary) = env_vars.first() {
                        write!(
                            f,
                            " (on Windows, environment variables set in PowerShell only persist for the current session; use `setx {primary} <value>` to make it permanent, then open a new terminal, or place a `.env` file containing `{primary}=<value>` in the current working directory)"
                        )?;
                    } else {
                        write!(
                            f,
                            " (on Windows, environment variables set in PowerShell only persist for the current session; use `setx` to make them permanent, then open a new terminal, or place a `.env` file in the current working directory)"
                        )?;
                    }
                }
                if let Some(hint) = hint {
                    write!(f, " — hint: {hint}")?;
                }
                Ok(())
            }
            Self::ContextWindowExceeded {
                model,
                estimated_input_tokens,
                requested_output_tokens,
                estimated_total_tokens,
                context_window_tokens,
            } => write!(
                f,
                "context_window_blocked for {model}: estimated input {estimated_input_tokens} + requested output {requested_output_tokens} = {estimated_total_tokens} tokens exceeds the {context_window_tokens}-token context window; compact the session or reduce request size before retrying"
            ),
            Self::ExpiredOAuthToken => {
                write!(
                    f,
                    "saved OAuth token is expired and no refresh token is available"
                )
            }
            Self::Auth(message) => write!(f, "auth error: {message}"),
            Self::InvalidApiKeyEnv(error) => {
                write!(f, "failed to read credential environment variable: {error}")
            }
            Self::Http(error) => {
                write!(f, "http error: {error}")?;
                // reqwest's own `Display` stops at "error sending request for
                // url (…)": since 0.12 it deliberately omits the source chain,
                // and `ApiError`'s `Error` impl exposes no `source()` — so the
                // only text that says *why* the send failed (connection reset,
                // TLS handshake failure, operation timed out) was unreachable
                // from anywhere. That is what eight identical retry lines
                // naming nothing but the URL cost us: a proxy cutting the
                // connection, a dead upstream and a plain timeout all rendered
                // the same, and the retry line is the only record a user has.
                let mut cause = std::error::Error::source(error);
                while let Some(source) = cause {
                    write!(f, ": {source}")?;
                    cause = source.source();
                }
                Ok(())
            }
            Self::Io(error) => write!(f, "io error: {error}"),
            Self::Json {
                provider,
                model,
                body_snippet,
                source,
            } => write!(
                f,
                "failed to parse {provider} response for model {model}: {source}; first 200 chars of body: {body_snippet}"
            ),
            Self::StreamStalled { provider, model, idle_timeout, .. } => write!(f,
                "{provider} stream for {model} produced no provider events for {} seconds", idle_timeout.as_secs()),
            Self::PartialStream { source, .. } => write!(f,
                "stream failed after provider events; automatic replay disabled: {source}"),
            Self::RequestAttemptsExhausted { attempts } => write!(f,
                "request attempt budget exhausted after {attempts} HTTP attempts"),
            Self::IncompleteStream {
                provider,
                model,
                body_snippet,
            } => write!(
                f,
                "{provider} stream for model {model} ended mid-frame (truncated response, likely a dropped connection or a proxy cutting the stream); first 200 chars of the incomplete tail: {body_snippet}"
            ),
            Self::ProviderRefusal { provider, model, category, explanation, .. } => {
                write!(f, "{provider} provider refused the request for model {model}")?;
                if let Some(category) = category {
                    write!(f, " (category: {category})")?;
                }
                if let Some(explanation) = explanation {
                    write!(f, ": {explanation}")?;
                }
                Ok(())
            }
            Self::Api {
                status,
                error_type,
                message,
                request_id,
                body,
                ..
            } => {
                if let (Some(error_type), Some(message)) = (error_type, message) {
                    write!(f, "api returned {status} ({error_type})")?;
                    if let Some(request_id) = request_id {
                        write!(f, " [trace {request_id}]")?;
                    }
                    write!(f, ": {message}")
                } else {
                    write!(f, "api returned {status}")?;
                    if let Some(request_id) = request_id {
                        write!(f, " [trace {request_id}]")?;
                    }
                    write!(f, ": {body}")
                }
            }
            Self::RetriesExhausted {
                attempts,
                last_error,
            } => write!(f, "api failed after {attempts} attempts: {last_error}"),
            Self::InvalidSseFrame(message) => write!(f, "invalid sse frame: {message}"),
            Self::BackoffOverflow {
                attempt,
                base_delay,
            } => write!(
                f,
                "retry backoff overflowed on attempt {attempt} with base delay {base_delay:?}"
            ),
            Self::RequestBodySizeExceeded {
                estimated_bytes,
                max_bytes,
                provider,
            } => write!(
                f,
                "request body size ({estimated_bytes} bytes) exceeds {provider} limit ({max_bytes} bytes); reduce prompt length or context before retrying"
            ),
            Self::Configuration(msg) => write!(f, "provider configuration error: {msg}"),
            Self::ToolCallingUnsupported { model } => write!(f,
                "model '{model}' does not support tool calling on the current endpoint; select a tool-capable model for agent work"
            ),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<reqwest::Error> for ApiError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

impl From<std::io::Error> for ApiError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json {
            provider: "unknown".to_string(),
            model: "unknown".to_string(),
            body_snippet: String::new(),
            source: value,
        }
    }
}

impl From<VarError> for ApiError {
    fn from(value: VarError) -> Self {
        Self::InvalidApiKeyEnv(value)
    }
}

fn looks_like_generic_fatal_wrapper(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    GENERIC_FATAL_WRAPPER_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

fn looks_like_context_window_error(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    CONTEXT_WINDOW_ERROR_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Truncate `body` so the resulting snippet contains at most `max_chars`
/// characters (counted by Unicode scalar values, not bytes), preserving the
/// leading slice of the body that the caller most often needs to inspect.
pub(crate) fn truncate_body_snippet(body: &str, max_chars: usize) -> String {
    let mut taken_chars = 0;
    let mut byte_end = 0;
    for (offset, character) in body.char_indices() {
        if taken_chars >= max_chars {
            break;
        }
        taken_chars += 1;
        byte_end = offset + character.len_utf8();
    }
    if taken_chars >= max_chars && byte_end < body.len() {
        format!("{}…", &body[..byte_end])
    } else {
        body[..byte_end].to_string()
    }
}

/// Render a provider [`ApiError`] as a user-facing message. Context-window
/// rejections get the detailed recovery block; other fatal wrappers get a
/// classified one-line summary with session + trace qualifiers; everything else
/// falls through to the error's own `Display`. Lives in `api` (not the CLI) so
/// every renderer — the engine's `EngineApiClient`, the CLI, future consumers —
/// shares one formatter.
#[must_use]
pub fn format_user_visible_api_error(session_id: &str, error: &ApiError) -> String {
    if error.is_context_window_failure() {
        format_context_window_blocked_error(session_id, error)
    } else if error.is_generic_fatal_wrapper() {
        let mut qualifiers = vec![format!("session {session_id}")];
        if let Some(request_id) = error.request_id() {
            qualifiers.push(format!("trace {request_id}"));
        }
        format!(
            "{} ({}): {}",
            error.safe_failure_class(),
            qualifiers.join(", "),
            error
        )
    } else {
        error.to_string()
    }
}

/// The detailed "Context window blocked" report with a token breakdown and a
/// recovery checklist (compact / resume-compact / fresh session / reduce scope).
#[must_use]
pub fn format_context_window_blocked_error(session_id: &str, error: &ApiError) -> String {
    let mut lines = vec![
        "Context window blocked".to_string(),
        "  Failure class    context_window_blocked".to_string(),
        format!("  Session          {session_id}"),
    ];

    if let Some(request_id) = error.request_id() {
        lines.push(format!("  Trace            {request_id}"));
    }

    match error {
        ApiError::ContextWindowExceeded {
            model,
            estimated_input_tokens,
            requested_output_tokens,
            estimated_total_tokens,
            context_window_tokens,
        } => {
            lines.push(format!("  Model            {model}"));
            lines.push(format!(
                "  Input estimate   ~{estimated_input_tokens} tokens (heuristic)"
            ));
            lines.push(format!(
                "  Requested output {requested_output_tokens} tokens"
            ));
            lines.push(format!(
                "  Total estimate   ~{estimated_total_tokens} tokens (heuristic)"
            ));
            lines.push(format!("  Context window   {context_window_tokens} tokens"));
        }
        ApiError::Api { message, body, .. } => {
            let detail = message.as_deref().unwrap_or(body).trim();
            if !detail.is_empty() {
                lines.push(format!(
                    "  Detail           {}",
                    truncate_body_snippet(detail, 120)
                ));
            }
        }
        ApiError::RetriesExhausted { last_error, .. } => {
            let detail = match last_error.as_ref() {
                ApiError::Api { message, body, .. } => message.as_deref().unwrap_or(body),
                other => return format_context_window_blocked_error(session_id, other),
            }
            .trim();
            if !detail.is_empty() {
                lines.push(format!(
                    "  Detail           {}",
                    truncate_body_snippet(detail, 120)
                ));
            }
        }
        _ => {}
    }

    lines.push(String::new());
    lines.push("Recovery".to_string());
    lines.push("  Compact          /compact".to_string());
    lines.push(format!(
        "  Resume compact   scode --resume {session_id} /compact"
    ));
    lines.push("  Fresh session    /clear --confirm".to_string());
    lines.push(
        "  Reduce scope     remove large pasted context/files or ask for a smaller slice"
            .to_string(),
    );
    lines.push("  Retry            rerun after compacting or reducing the request".to_string());

    lines.join("\n")
}

/// SSOT for which HTTP status codes are worth retrying: transient server,
/// gateway, and overload responses where the same request may succeed on a
/// later attempt. Every provider's error mapper routes its status check
/// through here so the retry set is defined in exactly one place.
///
/// Included:
/// - `408` request timeout, `409` conflict, `429` rate limit
/// - `500 502 503 504` server + gateway errors
/// - `520 522 524 525` Cloudflare origin/gateway failures, timeouts, and
///   edge↔origin SSL handshake failures (a 524 is the gateway giving up on a
///   slow upstream; the request may or may not have been processed, but
///   retrying matches every mainstream SDK and the win outweighs the rare
///   duplicate-generation risk)
/// - `529` Anthropic "Overloaded"
///
/// NOT included: `4xx` client errors (`400 401 403 404 413 422 …`) — a retry
/// with the same request can never fix them. (`408/409/429` are the deliberate
/// transient exceptions.) Gateway errors masquerading as `400` are handled
/// separately per provider via their body-sniffing `is_retryable_400`.
#[must_use]
pub const fn is_retryable_http_status(status: u16) -> bool {
    matches!(
        status,
        408 | 409 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524 | 525 | 529
    )
}

/// SSOT for the "gateway error wearing a 400 mask" heuristic: some gateways and
/// proxies return HTTP 400 with a body like "HTTP 400 from backend (no
/// parseable body)" when a transient network blip corrupts the exchange. These
/// are transport failures, not real bad requests, so they deserve the same
/// retry treatment as a 502. Genuine client errors (bad parameter, unknown
/// model, oversized prompt) never contain these phrases and still fail
/// immediately. Shared by every provider's error mapper.
#[must_use]
pub(crate) fn is_retryable_masked_400(status: reqwest::StatusCode, body: &str) -> bool {
    if status != reqwest::StatusCode::BAD_REQUEST {
        return false;
    }
    let lowered = body.to_ascii_lowercase();
    lowered.contains("no parseable body")
        || lowered.contains("connection reset")
        || lowered.contains("broken pipe")
        || lowered.contains("empty reply from server")
}

#[cfg(test)]
mod tests {
    use super::{is_retryable_http_status, truncate_body_snippet, ApiError, ErrorAction};

    /// Build an `ApiError::Api` with a given status/retryable flag/body for the
    /// classification tests. Mirrors what the provider mappers construct.
    fn api_error(status: u16, retryable: bool, body: &str) -> ApiError {
        ApiError::Api {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            error_type: None,
            message: None,
            request_id: None,
            body: body.to_string(),
            retryable,
            suggested_action: None,
            retry_after: None,
        }
    }

    #[test]
    fn action_buckets_map_who_can_act() {
        // Transport: retryable provider errors + truncated streams.
        assert_eq!(api_error(503, true, "").action(), ErrorAction::Transport);
        assert_eq!(
            ApiError::IncompleteStream {
                provider: "anthropic".into(),
                model: "claude".into(),
                body_snippet: "data: {".into(),
            }
            .action(),
            ErrorAction::Transport
        );

        // Model: context-window overflow (runtime compacts + retries).
        assert_eq!(
            ApiError::ContextWindowExceeded {
                model: "claude".into(),
                estimated_input_tokens: 1,
                requested_output_tokens: 1,
                estimated_total_tokens: 2,
                context_window_tokens: 1,
            }
            .action(),
            ErrorAction::Model
        );
        assert_eq!(
            api_error(400, false, "prompt is too long").action(),
            ErrorAction::Model
        );

        // Human: credentials / config / request-too-large / 401·403·413.
        assert_eq!(
            ApiError::missing_credentials("anthropic", &["ANTHROPIC_API_KEY"]).action(),
            ErrorAction::Human
        );
        assert_eq!(
            ApiError::Configuration("no model".into()).action(),
            ErrorAction::Human
        );
        assert_eq!(api_error(401, false, "").action(), ErrorAction::Human);
        assert_eq!(api_error(403, false, "").action(), ErrorAction::Human);
        assert_eq!(api_error(413, false, "").action(), ErrorAction::Human);
        assert_eq!(
            ApiError::RequestBodySizeExceeded {
                estimated_bytes: 9,
                max_bytes: 8,
                provider: "openai",
            }
            .action(),
            ErrorAction::Human
        );

        // Fatal: non-retryable provider error, bad local parse, malformed SSE.
        assert_eq!(api_error(404, false, "").action(), ErrorAction::Fatal);
        assert_eq!(
            ApiError::InvalidSseFrame("bad").action(),
            ErrorAction::Fatal
        );
    }

    #[test]
    fn is_retryable_is_exactly_the_transport_bucket() {
        // `is_retryable()` is now defined as `action() == Transport`; assert the
        // equivalence holds across every representative variant so the rewrite
        // is provably behavior-preserving.
        let cases = [
            api_error(503, true, ""),
            api_error(429, true, ""),
            api_error(400, false, "prompt is too long"),
            api_error(401, false, ""),
            api_error(404, false, ""),
            api_error(413, false, ""),
            ApiError::IncompleteStream {
                provider: "p".into(),
                model: "m".into(),
                body_snippet: "x".into(),
            },
            ApiError::ContextWindowExceeded {
                model: "m".into(),
                estimated_input_tokens: 1,
                requested_output_tokens: 1,
                estimated_total_tokens: 2,
                context_window_tokens: 1,
            },
            ApiError::missing_credentials("anthropic", &["ANTHROPIC_API_KEY"]),
            ApiError::Configuration("x".into()),
            ApiError::InvalidSseFrame("x"),
        ];
        for err in &cases {
            assert_eq!(
                err.is_retryable(),
                err.action() == ErrorAction::Transport,
                "is_retryable must equal (action == Transport) for {err:?}"
            );
        }
    }

    /// A transport failure must render its cause, not just the URL it failed
    /// to reach. Built from a real `reqwest::Error` because that type cannot be
    /// constructed directly, and a synthetic stand-in would prove nothing about
    /// what reqwest's own `Display` does and does not include.
    #[tokio::test]
    async fn http_error_display_carries_the_transport_cause() {
        // `no_proxy()` keeps this hermetic: with a system proxy configured,
        // reqwest would dial the proxy instead of the closed port and could
        // come back with a response rather than a transport error.
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client builds")
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 on loopback must refuse the connection");

        // The instrument has to be able to fail. If reqwest ever stops
        // attaching a cause, this test must say so instead of passing vacuously
        // against an error that has nothing to append.
        let cause = std::error::Error::source(&error)
            .map(ToString::to_string)
            .expect("a connect failure must carry its cause as a source");
        let reqwest_summary = error.to_string();

        let rendered = ApiError::Http(error).to_string();
        assert!(
            rendered.contains(&reqwest_summary),
            "must keep reqwest's own summary: {rendered}"
        );
        assert!(
            rendered.contains(&cause),
            "must append the source chain, else a timeout, a refused connection \
             and a proxy cutting the stream all render identically: {rendered} \
             (cause was {cause})"
        );
    }

    #[test]
    fn retryable_http_status_covers_gateway_and_overload_codes() {
        // Transient server / gateway / overload — retry may succeed.
        for status in [408, 409, 429, 500, 502, 503, 504, 520, 522, 524, 525, 529] {
            assert!(
                is_retryable_http_status(status),
                "{status} should be retryable"
            );
        }
        // Client errors — a retry with the same request can never fix them.
        for status in [200, 400, 401, 403, 404, 413, 422, 501] {
            assert!(
                !is_retryable_http_status(status),
                "{status} must not be retryable"
            );
        }
    }

    #[test]
    fn json_deserialize_error_includes_provider_model_and_truncated_body_snippet() {
        let raw_body = format!("{}{}", "x".repeat(190), "_TAIL_PAST_200_CHARS_MARKER_");
        let source = serde_json::from_str::<serde_json::Value>("{not json")
            .expect_err("invalid json should fail to parse");

        let error = ApiError::json_deserialize("Anthropic", "claude-opus-4-6", &raw_body, source);
        let rendered = error.to_string();

        assert!(
            rendered.starts_with("failed to parse Anthropic response for model claude-opus-4-6: "),
            "rendered error should lead with provider and model: {rendered}"
        );
        assert!(
            rendered.contains("first 200 chars of body: "),
            "rendered error should label the body snippet: {rendered}"
        );
        let snippet = rendered
            .split("first 200 chars of body: ")
            .nth(1)
            .expect("snippet section should be present");
        assert!(
            snippet.starts_with(&"x".repeat(190)),
            "snippet should preserve the leading characters of the body: {snippet}"
        );
        assert!(
            snippet.ends_with('…'),
            "snippet should signal truncation with an ellipsis: {snippet}"
        );
        assert!(
            !snippet.contains("_TAIL_PAST_200_CHARS_MARKER_"),
            "snippet should drop characters past the 200-char cap: {snippet}"
        );
        assert_eq!(error.safe_failure_class(), "runtime_io");
        assert_eq!(error.request_id(), None);
        assert!(!error.is_retryable());
    }

    #[test]
    fn truncate_body_snippet_keeps_short_bodies_intact() {
        assert_eq!(truncate_body_snippet("hello", 200), "hello");
        assert_eq!(truncate_body_snippet("", 200), "");
    }

    #[test]
    fn truncate_body_snippet_caps_long_bodies_at_max_chars() {
        let body = "a".repeat(250);
        let snippet = truncate_body_snippet(&body, 200);
        assert_eq!(snippet.chars().count(), 201, "200 chars + ellipsis");
        assert!(snippet.ends_with('…'));
        assert!(snippet.starts_with(&"a".repeat(200)));
    }

    #[test]
    fn truncate_body_snippet_does_not_split_multibyte_characters() {
        let body = "한글한글한글한글한글한글";
        let snippet = truncate_body_snippet(body, 4);
        assert_eq!(snippet, "한글한글…");
    }

    #[test]
    fn detects_generic_fatal_wrapper_and_classifies_it_as_provider_internal() {
        let error = ApiError::Api {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            error_type: Some("api_error".to_string()),
            message: Some(
                "Something went wrong while processing your request. Please try again, or use /new to start a fresh session."
                    .to_string(),
            ),
            request_id: Some("req_jobdori_123".to_string()),
            body: String::new(),
            retryable: true,
            suggested_action: None,
            retry_after: None,
        };

        assert!(error.is_generic_fatal_wrapper());
        assert_eq!(error.safe_failure_class(), "provider_internal");
        assert_eq!(error.request_id(), Some("req_jobdori_123"));
        assert!(error.to_string().contains("[trace req_jobdori_123]"));
    }

    #[test]
    fn retries_exhausted_preserves_nested_request_id_and_failure_class() {
        let error = ApiError::RetriesExhausted {
            attempts: 3,
            last_error: Box::new(ApiError::Api {
                status: reqwest::StatusCode::BAD_GATEWAY,
                error_type: Some("api_error".to_string()),
                message: Some(
                    "Something went wrong while processing your request. Please try again, or use /new to start a fresh session."
                        .to_string(),
                ),
                request_id: Some("req_nested_456".to_string()),
                body: String::new(),
                retryable: true,
                suggested_action: None,
                retry_after: None,
            }),
        };

        assert!(error.is_generic_fatal_wrapper());
        assert_eq!(error.safe_failure_class(), "provider_retry_exhausted");
        assert_eq!(error.request_id(), Some("req_nested_456"));
    }

    #[test]
    fn classifies_provider_context_window_errors() {
        let error = ApiError::Api {
            status: reqwest::StatusCode::BAD_REQUEST,
            error_type: Some("invalid_request_error".to_string()),
            message: Some(
                "This model's maximum context length is 200000 tokens, but your request used 230000 tokens."
                    .to_string(),
            ),
            request_id: Some("req_ctx_123".to_string()),
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        assert!(error.is_context_window_failure());
        assert_eq!(error.safe_failure_class(), "context_window");
        assert_eq!(error.request_id(), Some("req_ctx_123"));
    }

    #[test]
    fn classifies_openai_configured_limit_errors_as_context_window_failures() {
        let error = ApiError::Api {
            status: reqwest::StatusCode::BAD_REQUEST,
            error_type: Some("invalid_request_error".to_string()),
            message: Some(
                "Input tokens exceed the configured limit of 922000 tokens. Your messages resulted in 1860900 tokens. Please reduce the length of the messages."
                    .to_string(),
            ),
            request_id: Some("req_ctx_openai_123".to_string()),
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        assert!(error.is_context_window_failure());
        assert_eq!(error.safe_failure_class(), "context_window");
        assert_eq!(error.request_id(), Some("req_ctx_openai_123"));
    }

    /// Regression: the overflow a long Anthropic session actually gets is
    /// `input length and max_tokens exceed context limit`, raised as soon as
    /// `input + max_tokens` passes the window — long before the input alone
    /// does. That text matched none of the context-window markers, so the
    /// runtime never classified it: no compaction, no retry, and the raw
    /// provider text surfaced to the user.
    #[test]
    fn classifies_anthropic_input_plus_max_tokens_overflow_as_context_window() {
        let error = ApiError::Api {
            status: reqwest::StatusCode::BAD_REQUEST,
            error_type: Some("invalid_request_error".to_string()),
            message: Some(
                "input length and `max_tokens` exceed context limit: 150000 + 64000 > 200000, decrease input length or `max_tokens` and try again"
                    .to_string(),
            ),
            request_id: Some("req_ctx_limit_123".to_string()),
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        assert!(error.is_context_window_failure());
        assert_eq!(error.safe_failure_class(), "context_window");
    }

    #[test]
    fn missing_credentials_without_hint_renders_the_canonical_message() {
        // given
        let error = ApiError::missing_credentials(
            "Anthropic",
            &[
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "PROXY_AUTH_TOKEN",
            ],
        );

        // when
        let rendered = error.to_string();

        // then
        assert!(
            rendered.starts_with(
                "missing Anthropic credentials; export ANTHROPIC_API_KEY or CLAUDE_CODE_OAUTH_TOKEN or PROXY_AUTH_TOKEN before calling the Anthropic API"
            ),
            "rendered error should lead with the canonical missing-credential message: {rendered}"
        );
        assert!(
            !rendered.contains(" — hint: "),
            "no hint should be appended when none is supplied: {rendered}"
        );
    }

    #[test]
    fn missing_credentials_with_hint_appends_the_hint_after_base_message() {
        // given
        let error = ApiError::missing_credentials_with_hint(
            "Anthropic",
            &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "PROXY_AUTH_TOKEN"],
            "I see OPENAI_API_KEY is set — if you meant to use the OpenAI-compat provider, prefix your model name with `openai/` so prefix routing selects it.",
        );

        // when
        let rendered = error.to_string();

        // then
        assert!(
            rendered.starts_with("missing Anthropic credentials;"),
            "hint should be appended, not replace the base message: {rendered}"
        );
        let hint_marker = " — hint: I see OPENAI_API_KEY is set — if you meant to use the OpenAI-compat provider, prefix your model name with `openai/` so prefix routing selects it.";
        assert!(
            rendered.ends_with(hint_marker),
            "rendered error should end with the hint: {rendered}"
        );
        // Classification semantics are unaffected by the presence of a hint.
        assert_eq!(error.safe_failure_class(), "provider_auth");
        assert!(!error.is_retryable());
        assert_eq!(error.request_id(), None);
    }
}
