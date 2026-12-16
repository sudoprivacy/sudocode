use std::fmt::{Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod jsonl_file;
mod response_capture;
mod retry_diagnostics;
use jsonl_file::{JsonlFile, Rotation};
pub use response_capture::{
    ResponseArchive, ResponseCaptureEnd, ResponseCaptureMetadata, ResponseRecorder,
};
pub use retry_diagnostics::{Outage, RetryDiagnostics, RetryNotices};

const SUDOCLAW_LOG_ROTATE_AFTER_BYTES: u64 = 10 * 1024 * 1024; // 10MB
const SUDOCLAW_LOG_MAX_ROTATED_FILES: usize = 3;

pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_APP_NAME: &str = "sudocode";
pub const DEFAULT_RUNTIME: &str = "rust";
pub const DEFAULT_AGENTIC_BETA: &str = "claude-code-20250219";
pub const DEFAULT_PROMPT_CACHING_SCOPE_BETA: &str = "prompt-caching-scope-2026-01-05";
pub const ADVANCED_TOOL_USE_BETA: &str = "advanced-tool-use-2025-11-20";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientIdentity {
    pub app_name: String,
    pub app_version: String,
    pub runtime: String,
}

impl ClientIdentity {
    #[must_use]
    pub fn new(app_name: impl Into<String>, app_version: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            app_version: app_version.into(),
            runtime: DEFAULT_RUNTIME.to_string(),
        }
    }

    #[must_use]
    pub fn with_runtime(mut self, runtime: impl Into<String>) -> Self {
        self.runtime = runtime.into();
        self
    }

    #[must_use]
    pub fn user_agent(&self) -> String {
        format!("{}/{}", self.app_name, self.app_version)
    }
}

impl Default for ClientIdentity {
    fn default() -> Self {
        Self::new(DEFAULT_APP_NAME, env!("CARGO_PKG_VERSION"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicRequestProfile {
    pub anthropic_version: String,
    pub client_identity: ClientIdentity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub betas: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra_body: Map<String, Value>,
}

impl AnthropicRequestProfile {
    #[must_use]
    pub fn new(client_identity: ClientIdentity) -> Self {
        Self {
            anthropic_version: DEFAULT_ANTHROPIC_VERSION.to_string(),
            client_identity,
            betas: vec![
                DEFAULT_AGENTIC_BETA.to_string(),
                DEFAULT_PROMPT_CACHING_SCOPE_BETA.to_string(),
                ADVANCED_TOOL_USE_BETA.to_string(),
            ],
            extra_body: Map::new(),
        }
    }

    #[must_use]
    pub fn with_beta(mut self, beta: impl Into<String>) -> Self {
        let beta = beta.into();
        if !self.betas.contains(&beta) {
            self.betas.push(beta);
        }
        self
    }

    #[must_use]
    pub fn with_betas(mut self, betas: Vec<String>) -> Self {
        self.betas = betas;
        self
    }

    #[must_use]
    pub fn with_extra_body(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra_body.insert(key.into(), value);
        self
    }

    #[must_use]
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                "anthropic-version".to_string(),
                self.anthropic_version.clone(),
            ),
            ("user-agent".to_string(), self.client_identity.user_agent()),
        ];
        if !self.betas.is_empty() {
            headers.push(("anthropic-beta".to_string(), self.betas.join(",")));
        }
        headers
    }

    pub fn render_json_body<T: Serialize>(&self, request: &T) -> Result<Value, serde_json::Error> {
        let mut body = serde_json::to_value(request)?;
        let object = body.as_object_mut().ok_or_else(|| {
            serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request body must serialize to a JSON object",
            ))
        })?;
        // Additive: extra body params never clobber a field the serialized
        // request itself carries (`model`, `messages`, `max_tokens`, …).
        for (key, value) in &self.extra_body {
            if !object.contains_key(key) {
                object.insert(key.clone(), value.clone());
            }
        }
        if !self.betas.is_empty() {
            object.insert(
                "betas".to_string(),
                Value::Array(self.betas.iter().cloned().map(Value::String).collect()),
            );
        }
        Ok(body)
    }
}

impl Default for AnthropicRequestProfile {
    fn default() -> Self {
        Self::new(ClientIdentity::default())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsEvent {
    pub namespace: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub properties: Map<String, Value>,
}

impl AnalyticsEvent {
    #[must_use]
    pub fn new(namespace: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            action: action.into(),
            properties: Map::new(),
        }
    }

    #[must_use]
    pub fn with_property(mut self, key: impl Into<String>, value: Value) -> Self {
        self.properties.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionTraceRecord {
    pub session_id: String,
    pub sequence: u64,
    pub name: String,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub attributes: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TelemetryEvent {
    HttpRequestStarted {
        session_id: String,
        /// Unique request ID for tracking and reconciliation with LLM providers.
        request_id: String,
        attempt: u32,
        method: String,
        path: String,
        timestamp_ms: u64,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        attributes: Map<String, Value>,
    },
    HttpRequestSucceeded {
        session_id: String,
        /// Unique request ID for tracking and reconciliation with LLM providers.
        request_id: String,
        attempt: u32,
        method: String,
        path: String,
        status: u16,
        /// Timestamp when the request started (for duration calculation).
        start_timestamp_ms: u64,
        /// Timestamp when the request completed.
        end_timestamp_ms: u64,
        /// Request duration in milliseconds.
        duration_ms: u64,
        /// Request ID returned by the LLM provider (for reconciliation).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        attributes: Map<String, Value>,
    },
    HttpRequestFailed {
        session_id: String,
        /// Unique request ID for tracking and reconciliation with LLM providers.
        request_id: String,
        attempt: u32,
        method: String,
        path: String,
        error: String,
        retryable: bool,
        /// Timestamp when the request started.
        start_timestamp_ms: u64,
        /// Timestamp when the request failed.
        end_timestamp_ms: u64,
        /// Request duration in milliseconds.
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        attributes: Map<String, Value>,
    },
    /// The model transport captures the body on the first HTTP attempt.
    /// A replay with a new wire ID links to this record through
    /// `request_started.attributes.initial_request_id` in the same session.
    HttpRequestDebug {
        session_id: String,
        /// Unique request ID for tracking and reconciliation with LLM providers.
        request_id: String,
        timestamp_ms: u64,
        url: String,
        method: String,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        headers: Map<String, Value>,
        body: Value,
    },
    /// Response content for debugging and troubleshooting.
    HttpResponseDebug {
        session_id: String,
        /// Unique request ID for tracking and reconciliation with LLM providers.
        request_id: String,
        timestamp_ms: u64,
        status: u16,
        /// Response headers from the LLM provider.
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        headers: Map<String, Value>,
        /// Response body (may be truncated for very large responses).
        body: Value,
    },
    /// Token usage snapshot emitted after a streaming response completes.
    HttpResponseUsage {
        session_id: String,
        /// Unique request ID for tracking this usage.
        request_id: String,
        timestamp_ms: u64,
        input_tokens: u32,
        output_tokens: u32,
        cache_creation_input_tokens: u32,
        cache_read_input_tokens: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_total_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_units: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_currency: Option<String>,
    },
    Analytics(AnalyticsEvent),
    SessionTrace(SessionTraceRecord),
    /// Emitted when a scode session starts.
    SessionStarted {
        session_id: String,
        timestamp_ms: u64,
        version: String,
        cwd: String,
        mode: String,
        model: String,
    },
    /// Emitted when a scode session ends.
    SessionEnded {
        session_id: String,
        timestamp_ms: u64,
        total_turns: u32,
        total_input_tokens: u64,
        total_output_tokens: u64,
        duration_ms: u64,
    },
}

pub trait TelemetrySink: Send + Sync {
    fn record(&self, event: TelemetryEvent);
}

#[derive(Default)]
pub struct MemoryTelemetrySink {
    events: Mutex<Vec<TelemetryEvent>>,
}

impl MemoryTelemetrySink {
    #[must_use]
    pub fn events(&self) -> Vec<TelemetryEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl TelemetrySink for MemoryTelemetrySink {
    fn record(&self, event: TelemetryEvent) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }
}

/// Raw JSONL events with whole-record appends shared across processes.
pub struct JsonlTelemetrySink {
    file: JsonlFile,
}

impl Debug for JsonlTelemetrySink {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlTelemetrySink")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

impl JsonlTelemetrySink {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, std::io::Error> {
        Ok(Self {
            file: JsonlFile::new(path.as_ref(), None)?,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

impl TelemetrySink for JsonlTelemetrySink {
    fn record(&self, event: TelemetryEvent) {
        let _ = self.file.append_json(&event);
    }
}

/// A telemetry sink that writes logs to sudoclaw.log or scode.log.
///
/// This sink detects the runtime mode:
/// - If `SCODE_LOG_PATH` environment variable is set, uses that path
/// - If `SUDOWORK_CHILD_PROCESS` is set, writes to ~/.nexus/logs/sudoclaw.log (child process mode)
/// - Otherwise, writes to ~/.nexus/logs/scode.log (standalone mode)
///
/// Supports log rotation when file exceeds 10MB, keeping up to 3 rotated files.
/// Processes sharing a path coordinate complete records and rotation through
/// one persistent sibling lock file, and always append to the active data file.
pub struct SudoclawLogSink {
    file: JsonlFile,
}

impl Debug for SudoclawLogSink {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SudoclawLogSink")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

impl SudoclawLogSink {
    /// Creates a new `SudoclawLogSink` with automatic path detection.
    pub fn new() -> Result<Self, std::io::Error> {
        let path = Self::resolve_log_path()?;
        Self::with_path(&path)
    }

    /// Creates a new `SudoclawLogSink` with a specific path.
    pub fn with_path(path: impl AsRef<Path>) -> Result<Self, std::io::Error> {
        Ok(Self {
            file: JsonlFile::new(
                path.as_ref(),
                Some(Rotation {
                    max_bytes: SUDOCLAW_LOG_ROTATE_AFTER_BYTES,
                    retained_files: SUDOCLAW_LOG_MAX_ROTATED_FILES,
                }),
            )?,
        })
    }

    /// Resolves the log file path based on environment variables and runtime mode.
    ///
    /// Priority:
    /// 1. `SCODE_LOG_PATH` environment variable (if set)
    /// 2. `SUDOWORK_CHILD_PROCESS` environment variable (if set) -> ~/.nexus/logs/sudoclaw.log
    /// 3. Default -> ~/.nexus/logs/scode.log
    fn resolve_log_path() -> Result<PathBuf, std::io::Error> {
        // Check for explicit log path override
        if let Ok(log_path) = std::env::var("SCODE_LOG_PATH") {
            return Ok(PathBuf::from(log_path));
        }

        // Determine log directory
        let log_dir = dirs::home_dir()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Could not determine home directory",
                )
            })?
            .join(".nexus")
            .join("logs");

        // Check if running as child process
        let log_filename = if std::env::var("SUDOWORK_CHILD_PROCESS").is_ok() {
            "sudoclaw.log"
        } else {
            "scode.log"
        };

        Ok(log_dir.join(log_filename))
    }

    /// Returns the path to the log file.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.file.path()
    }
}

impl SudoclawLogSink {
    /// Write through the same local serializer/rotation path, letting a caller
    /// with an existing diagnostic policy report IO failures without recursion.
    #[inline]
    pub fn try_record(&self, event: &TelemetryEvent) -> Result<(), std::io::Error> {
        self.file.append_json(&format_log_entry(event))
    }
}

impl TelemetrySink for SudoclawLogSink {
    fn record(&self, event: TelemetryEvent) {
        if let Err(error) = self.try_record(&event) {
            eprintln!("[scode telemetry] Failed to write log: {error}");
        }
    }
}

/// Formats a `TelemetryEvent` into a structured log entry.
fn format_log_entry(event: &TelemetryEvent) -> Map<String, Value> {
    let mut entry = Map::new();

    entry.insert("timestamp".to_string(), Value::String(format_timestamp()));

    // Set log level based on event type
    let level = match event {
        TelemetryEvent::HttpRequestDebug { .. } | TelemetryEvent::HttpResponseDebug { .. } => {
            "debug"
        }
        TelemetryEvent::HttpRequestFailed { .. } => "warn",
        _ => "info",
    };
    entry.insert("level".to_string(), Value::String(level.to_string()));

    let (session_id, event_name, attributes) = extract_event_info(event);

    entry.insert("session_id".to_string(), Value::String(session_id));
    entry.insert("component".to_string(), Value::String("scode".to_string()));
    entry.insert("event".to_string(), Value::String(event_name));

    if !attributes.is_empty() {
        entry.insert("attributes".to_string(), Value::Object(attributes));
    }

    entry
}

/// Extracts event information from a `TelemetryEvent`.
fn extract_event_info(event: &TelemetryEvent) -> (String, String, Map<String, Value>) {
    let (session_id, name) = match event {
        TelemetryEvent::Analytics(event) => {
            let mut attrs = event.properties.clone();
            attrs.insert("namespace".into(), Value::String(event.namespace.clone()));
            attrs.insert("action".into(), Value::String(event.action.clone()));
            return (String::new(), "event".into(), attrs);
        }
        TelemetryEvent::SessionTrace(record) => {
            return (
                record.session_id.clone(),
                record.name.clone(),
                record.attributes.clone(),
            );
        }
        TelemetryEvent::HttpRequestStarted { session_id, .. } => (session_id, "request_started"),
        TelemetryEvent::HttpRequestSucceeded { session_id, .. } => {
            (session_id, "request_succeeded")
        }
        TelemetryEvent::HttpRequestFailed { session_id, .. } => (session_id, "request_failed"),
        TelemetryEvent::HttpRequestDebug { session_id, .. } => (session_id, "request_debug"),
        TelemetryEvent::HttpResponseDebug { session_id, .. } => (session_id, "response_debug"),
        TelemetryEvent::HttpResponseUsage { session_id, .. } => (session_id, "response_usage"),
        TelemetryEvent::SessionStarted { session_id, .. } => (session_id, "session_started"),
        TelemetryEvent::SessionEnded { session_id, .. } => (session_id, "session_ended"),
    };
    // Event serialization owns field names and optional-value omission. The log
    // envelope only flattens attributes, with canonical event fields winning.
    // These variants contain only strings, integers, booleans and JSON values.
    let Value::Object(mut fields) =
        serde_json::to_value(event).expect("serializable telemetry event")
    else {
        unreachable!("telemetry events serialize as objects")
    };
    fields.remove("type");
    fields.remove("session_id");
    let mut attrs = match fields.remove("attributes") {
        Some(Value::Object(attrs)) => attrs,
        _ => Map::new(),
    };
    match event {
        TelemetryEvent::SessionStarted { .. } | TelemetryEvent::SessionEnded { .. } => {
            fields.remove("timestamp_ms");
        }
        TelemetryEvent::HttpRequestDebug { .. } | TelemetryEvent::HttpResponseDebug { .. } => {
            // The structured log keeps empty headers; the raw event omits them.
            fields
                .entry("headers")
                .or_insert_with(|| Value::Object(Map::new()));
        }
        _ => {}
    }
    attrs.extend(fields);
    (session_id.clone(), name.into(), attrs)
}

/// Formats the current timestamp in ISO 8601 format.
fn format_timestamp() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

/// Identity and start time of one HTTP request attempt.
#[derive(Debug, Clone, Copy)]
pub struct HttpRequestAttempt<'a> {
    pub request_id: &'a str,
    pub attempt: u32,
    pub method: &'a str,
    pub path: &'a str,
    pub start_timestamp_ms: u64,
}

/// Provider token counters, including an optional independently reported aggregate.
#[derive(Debug, Clone, Copy, Default)]
pub struct UsageTokens {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_creation_input_tokens: u32,
    pub cache_read_input_tokens: u32,
    pub reported_total_tokens: Option<u32>,
}

/// Optional provider cost fields; either field may be absent independently.
#[derive(Debug, Clone, Copy, Default)]
pub struct UsageCost<'a> {
    pub units: Option<u64>,
    pub currency: Option<&'a str>,
}

/// Env switch that puts full request bodies in the log.
pub const LOG_BODIES_ENV: &str = "SCODE_LOG_BODIES";

/// Whether `request_debug` carries the full request body.
///
/// A request body is the whole conversation, so it grows with every turn: on a
/// long session each one was about 1 MB and made up 98% of `scode.log`, which
/// then rotated every couple of minutes and lost the evidence it was kept for.
/// The metadata events stay; the body is opt-in for whoever is capturing.
#[must_use]
pub fn log_request_bodies() -> bool {
    bodies_enabled(std::env::var(LOG_BODIES_ENV).ok().as_deref())
}

fn bodies_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| !matches!(value.trim(), "" | "0" | "false" | "off"))
}

/// What is left of a request body when bodies are not logged: its shape, so a
/// reader can still tell a long conversation from a short one.
fn omitted_request_body(body: &Value) -> Value {
    let mut summary = Map::new();
    summary.insert(
        "omitted".into(),
        Value::String(format!("set {LOG_BODIES_ENV}=1 to log request bodies")),
    );
    for key in ["model", "stream", "max_tokens"] {
        if let Some(value) = body.get(key) {
            summary.insert(key.into(), value.clone());
        }
    }
    for key in ["messages", "input", "tools"] {
        if let Some(items) = body.get(key).and_then(Value::as_array) {
            summary.insert(format!("{key}_count"), items.len().into());
        }
    }
    Value::Object(summary)
}

#[derive(Clone)]
pub struct SessionTracer {
    session_id: String,
    sequence: Arc<AtomicU64>,
    sink: Arc<dyn TelemetrySink>,
    response_archive: Option<Arc<dyn ResponseArchive>>,
    restricted: Arc<AtomicBool>,
}

impl Debug for SessionTracer {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTracer")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl SessionTracer {
    #[must_use]
    pub fn new(session_id: impl Into<String>, sink: Arc<dyn TelemetrySink>) -> Self {
        Self {
            session_id: session_id.into(),
            sequence: Arc::new(AtomicU64::new(0)),
            sink,
            response_archive: None,
            restricted: Arc::default(),
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn with_response_archive(mut self, archive: Arc<dyn ResponseArchive>) -> Self {
        self.response_archive = Some(archive);
        self
    }

    /// Once sensitive content may enter this history, subsequent requests and
    /// sibling tracer clones must not opt back into body capture.
    pub fn restrict_content(&self) {
        self.restricted.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn content_restricted(&self) -> bool {
        self.restricted.load(Ordering::Acquire)
    }

    #[inline]
    #[must_use]
    pub fn has_response_archive(&self) -> bool {
        self.response_archive.is_some() && !self.content_restricted()
    }

    #[must_use]
    pub fn begin_response_capture(
        &self,
        metadata: ResponseCaptureMetadata,
    ) -> Option<Box<dyn ResponseRecorder>> {
        if !self.has_response_archive() {
            return None;
        }
        let archive = self.response_archive.as_ref()?;
        let request_id = metadata.request_id.clone();
        match archive.begin(metadata) {
            Ok(recorder) => Some(recorder),
            Err(error) => {
                self.record(
                    "response_capture_unavailable",
                    serde_json::Map::from_iter([
                        ("request_id".into(), Value::String(request_id)),
                        ("reason".into(), Value::String(error.to_string())),
                    ]),
                );
                None
            }
        }
    }

    pub fn record(&self, name: impl Into<String>, attributes: Map<String, Value>) {
        let mut attributes = attributes;
        if self.content_restricted() {
            // Providers can echo tool results in any error field, including
            // nested causes. Retain counters, flags and local correlation IDs.
            attributes.retain(|key, value| {
                value.is_number()
                    || value.is_boolean()
                    || (key == "request_id" && value.is_string())
            });
        }
        let record = SessionTraceRecord {
            session_id: self.session_id.clone(),
            sequence: self.sequence.fetch_add(1, Ordering::Relaxed),
            name: name.into(),
            timestamp_ms: current_timestamp_ms(),
            attributes,
        };
        self.sink.record(TelemetryEvent::SessionTrace(record));
    }

    pub fn record_http_request_started(
        &self,
        request_id: impl Into<String>,
        attempt: u32,
        method: impl Into<String>,
        path: impl Into<String>,
        attributes: Map<String, Value>,
    ) {
        // Only record once - no duplicate SessionTrace
        self.sink.record(TelemetryEvent::HttpRequestStarted {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            attempt,
            method: method.into(),
            path: path.into(),
            timestamp_ms: current_timestamp_ms(),
            attributes,
        });
    }

    pub fn record_http_request_succeeded(
        &self,
        request: HttpRequestAttempt<'_>,
        status: u16,
        provider_request_id: Option<String>,
        attributes: Map<String, Value>,
    ) {
        let HttpRequestAttempt {
            request_id,
            attempt,
            method,
            path,
            start_timestamp_ms,
        } = request;
        let end_timestamp_ms = current_timestamp_ms();
        let duration_ms = end_timestamp_ms.saturating_sub(start_timestamp_ms);
        // Only record once - no duplicate SessionTrace
        self.sink.record(TelemetryEvent::HttpRequestSucceeded {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            attempt,
            method: method.into(),
            path: path.into(),
            status,
            start_timestamp_ms,
            end_timestamp_ms,
            duration_ms,
            provider_request_id,
            attributes,
        });
    }

    pub fn record_http_request_failed(
        &self,
        request: HttpRequestAttempt<'_>,
        error: impl Into<String>,
        retryable: bool,
        attributes: Map<String, Value>,
    ) {
        let HttpRequestAttempt {
            request_id,
            attempt,
            method,
            path,
            start_timestamp_ms,
        } = request;
        let end_timestamp_ms = current_timestamp_ms();
        let duration_ms = end_timestamp_ms.saturating_sub(start_timestamp_ms);
        // Only record once - no duplicate SessionTrace
        self.sink.record(TelemetryEvent::HttpRequestFailed {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            attempt,
            method: method.into(),
            path: path.into(),
            error: if self.content_restricted() {
                "model_request_failed".into()
            } else {
                error.into()
            },
            retryable,
            start_timestamp_ms,
            end_timestamp_ms,
            duration_ms,
            attributes: if self.content_restricted() {
                Map::new()
            } else {
                attributes
            },
        });
    }

    pub fn record_http_request_debug(
        &self,
        request_id: impl Into<String>,
        url: impl Into<String>,
        method: impl Into<String>,
        headers: Map<String, Value>,
        body: Value,
    ) {
        // Only record once - no duplicate SessionTrace
        if self.content_restricted() {
            return;
        }
        self.sink.record(TelemetryEvent::HttpRequestDebug {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            timestamp_ms: current_timestamp_ms(),
            url: url.into(),
            method: method.into(),
            headers,
            body: if log_request_bodies() {
                body
            } else {
                omitted_request_body(&body)
            },
        });
    }

    pub fn record_http_response_debug(
        &self,
        request_id: impl Into<String>,
        status: u16,
        headers: Map<String, Value>,
        body: Value,
    ) {
        // Only record once - no duplicate SessionTrace
        if self.content_restricted() {
            return;
        }
        self.sink.record(TelemetryEvent::HttpResponseDebug {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            timestamp_ms: current_timestamp_ms(),
            status,
            headers,
            body,
        });
    }

    pub fn record_usage(
        &self,
        request_id: impl Into<String>,
        input_tokens: u32,
        output_tokens: u32,
        cache_creation_input_tokens: u32,
        cache_read_input_tokens: u32,
    ) {
        self.record_usage_with_cost(
            request_id,
            input_tokens,
            output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
            UsageCost::default(),
        );
    }

    pub fn record_usage_with_cost(
        &self,
        request_id: impl Into<String>,
        input_tokens: u32,
        output_tokens: u32,
        cache_creation_input_tokens: u32,
        cache_read_input_tokens: u32,
        cost: UsageCost<'_>,
    ) {
        self.record_usage_snapshot(
            request_id,
            UsageTokens {
                input_tokens,
                output_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                reported_total_tokens: None,
            },
            cost,
        );
    }

    /// Preserve a provider aggregate even when its token allocation is unavailable.
    pub fn record_usage_snapshot(
        &self,
        request_id: impl Into<String>,
        tokens: UsageTokens,
        cost: UsageCost<'_>,
    ) {
        self.sink.record(TelemetryEvent::HttpResponseUsage {
            session_id: self.session_id.clone(),
            request_id: request_id.into(),
            timestamp_ms: current_timestamp_ms(),
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            cache_creation_input_tokens: tokens.cache_creation_input_tokens,
            cache_read_input_tokens: tokens.cache_read_input_tokens,
            reported_total_tokens: tokens.reported_total_tokens,
            cost_units: cost.units,
            cost_currency: cost.currency.map(ToOwned::to_owned),
        });
    }

    pub fn record_analytics(&self, event: AnalyticsEvent) {
        // Only record once - no duplicate SessionTrace
        if !self.content_restricted() {
            self.sink.record(TelemetryEvent::Analytics(event));
        }
    }

    pub fn record_session_started(
        &self,
        version: impl Into<String>,
        cwd: impl Into<String>,
        mode: impl Into<String>,
        model: impl Into<String>,
    ) {
        // Only record once - no duplicate SessionTrace
        self.sink.record(TelemetryEvent::SessionStarted {
            session_id: self.session_id.clone(),
            timestamp_ms: current_timestamp_ms(),
            version: version.into(),
            cwd: cwd.into(),
            mode: mode.into(),
            model: model.into(),
        });
    }

    pub fn record_session_ended(
        &self,
        total_turns: u32,
        total_input_tokens: u64,
        total_output_tokens: u64,
        duration_ms: u64,
    ) {
        // Only record once - no duplicate SessionTrace
        self.sink.record(TelemetryEvent::SessionEnded {
            session_id: self.session_id.clone(),
            timestamp_ms: current_timestamp_ms(),
            total_turns,
            total_input_tokens,
            total_output_tokens,
            duration_ms,
        });
    }

    /// Record a prompt error that occurred during a turn.
    pub fn record_prompt_error(
        &self,
        error_type: impl Into<String>,
        error_message: impl Into<String>,
    ) {
        let error_type = error_type.into();
        let error_message = error_message.into();
        let mut attributes = Map::new();
        attributes.insert("error_type".to_string(), Value::String(error_type));
        attributes.insert("error_message".to_string(), Value::String(error_message));
        self.record("prompt_error", attributes);
    }

    /// Record a stream error that occurred while reading the response body.
    pub fn record_stream_error(&self, error: StreamErrorTelemetry) {
        let mut attributes = Map::new();
        attributes.insert("request_id".to_string(), Value::String(error.request_id));
        attributes.insert("model".to_string(), Value::String(error.model));
        attributes.insert("chunks_read".to_string(), Value::from(error.chunks_read));
        attributes.insert(
            "sse_events_read".to_string(),
            Value::from(error.sse_events_read),
        );
        attributes.insert("usage_seen".to_string(), Value::Bool(error.usage_seen));
        attributes.insert(
            "stream_finished".to_string(),
            Value::Bool(error.stream_finished),
        );
        attributes.insert(
            "error_message".to_string(),
            Value::String(error.error_message),
        );
        attributes.insert("error_chain".to_string(), Value::String(error.error_chain));
        self.record("stream_error", attributes);
    }
}

#[derive(Debug, Clone)]
pub struct StreamErrorTelemetry {
    pub request_id: String,
    pub model: String,
    pub chunks_read: u64,
    pub sse_events_read: u64,
    pub usage_seen: bool,
    pub stream_finished: bool,
    pub error_message: String,
    pub error_chain: String,
}

/// Mask sensitive header values for debug capture logs.
/// Authorization and x-api-key headers are redacted.
#[must_use]
pub fn mask_sensitive_headers(headers: &[(String, String)]) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in headers {
        let lower = key.to_ascii_lowercase();
        let masked = if lower == "authorization" || lower == "x-api-key" {
            mask_credential_value(value)
        } else {
            value.clone()
        };
        map.insert(key.clone(), Value::String(masked));
    }
    map
}

fn mask_credential_value(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(token) = trimmed.strip_prefix("Bearer ") {
        let visible = &token[..token.len().min(10)];
        return format!("Bearer {visible}... (hidden)");
    }
    let visible = &trimmed[..trimmed.len().min(10)];
    format!("{visible}... (hidden)")
}

fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn request_profile_emits_headers_and_merges_body() {
        let profile = AnthropicRequestProfile::new(
            ClientIdentity::new("sudocode", "1.2.3").with_runtime("rust-cli"),
        )
        .with_beta("tools-2026-04-01")
        .with_extra_body("metadata", serde_json::json!({"source": "test"}));

        assert_eq!(
            profile.header_pairs(),
            vec![
                (
                    "anthropic-version".to_string(),
                    DEFAULT_ANTHROPIC_VERSION.to_string()
                ),
                ("user-agent".to_string(), "sudocode/1.2.3".to_string()),
                (
                    "anthropic-beta".to_string(),
                    "claude-code-20250219,prompt-caching-scope-2026-01-05,advanced-tool-use-2025-11-20,tools-2026-04-01"
                        .to_string(),
                ),
            ]
        );

        let body = profile
            .render_json_body(&serde_json::json!({"model": "claude-sonnet"}))
            .expect("body should serialize");
        assert_eq!(
            body["metadata"]["source"],
            Value::String("test".to_string())
        );
        assert_eq!(
            body["betas"],
            serde_json::json!([
                "claude-code-20250219",
                "prompt-caching-scope-2026-01-05",
                "advanced-tool-use-2025-11-20",
                "tools-2026-04-01"
            ])
        );
    }

    #[test]
    fn session_tracer_records_structured_events() {
        let sink = Arc::new(MemoryTelemetrySink::default());
        let tracer = SessionTracer::new("session-123", sink.clone());

        tracer.record_http_request_started("req_test-123", 1, "POST", "/v1/messages", Map::new());
        tracer.record_analytics(
            AnalyticsEvent::new("cli", "prompt_sent")
                .with_property("model", Value::String("claude-opus".to_string())),
        );

        let events = sink.events();
        // No more duplicate SessionTrace records - only one event per call
        assert!(matches!(
            &events[0],
            TelemetryEvent::HttpRequestStarted {
                session_id,
                request_id,
                attempt: 1,
                method,
                path,
                ..
            } if session_id == "session-123" && request_id == "req_test-123" && method == "POST" && path == "/v1/messages"
        ));
        assert!(matches!(&events[1], TelemetryEvent::Analytics(_)));
    }

    #[test]
    fn jsonl_sink_persists_events() {
        let path =
            std::env::temp_dir().join(format!("telemetry-jsonl-{}.log", current_timestamp_ms()));
        let sink = JsonlTelemetrySink::new(&path).expect("sink should create file");

        sink.record(TelemetryEvent::Analytics(
            AnalyticsEvent::new("cli", "turn_completed").with_property("ok", Value::Bool(true)),
        ));

        let contents = std::fs::read_to_string(&path).expect("telemetry log should be readable");
        assert!(contents.contains("\"type\":\"analytics\""));
        assert!(contents.contains("\"action\":\"turn_completed\""));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn usage_log_entry_includes_cost_fields() {
        let sink = Arc::new(MemoryTelemetrySink::default());
        let tracer = SessionTracer::new("session-123", sink);

        tracer.record_usage_with_cost(
            "req-usage",
            500,
            200,
            0,
            100,
            UsageCost {
                units: Some(43_700),
                currency: Some("sudo_point"),
            },
        );

        let event = TelemetryEvent::HttpResponseUsage {
            session_id: "session-123".to_string(),
            request_id: "req-usage".to_string(),
            timestamp_ms: 2000,
            input_tokens: 500,
            output_tokens: 200,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 100,
            reported_total_tokens: None,
            cost_units: Some(43_700),
            cost_currency: Some("sudo_point".to_string()),
        };
        let entry = format_log_entry(&event);

        assert_eq!(entry["event"], Value::String("response_usage".to_string()));
        assert_eq!(entry["attributes"]["cost_units"], Value::from(43_700));
        assert_eq!(
            entry["attributes"]["cost_currency"],
            Value::String("sudo_point".to_string())
        );
    }

    #[test]
    #[serial]
    fn sudoclaw_log_sink_resolves_child_process_path() {
        std::env::set_var("SUDOWORK_CHILD_PROCESS", "1");
        let path = SudoclawLogSink::resolve_log_path().expect("should resolve path");
        assert!(path.to_string_lossy().contains("sudoclaw.log"));
        std::env::remove_var("SUDOWORK_CHILD_PROCESS");
    }

    #[test]
    #[serial]
    fn sudoclaw_log_sink_resolves_standalone_path() {
        std::env::remove_var("SUDOWORK_CHILD_PROCESS");
        std::env::remove_var("SCODE_LOG_PATH");
        let path = SudoclawLogSink::resolve_log_path().expect("should resolve path");
        assert!(path.to_string_lossy().contains("scode.log"));
    }

    #[test]
    #[serial]
    fn sudoclaw_log_sink_respects_env_override() {
        std::env::set_var("SCODE_LOG_PATH", "/custom/path.log");
        let path = SudoclawLogSink::resolve_log_path().expect("should resolve path");
        assert_eq!(path.to_string_lossy(), "/custom/path.log");
        std::env::remove_var("SCODE_LOG_PATH");
    }

    #[test]
    fn sudoclaw_log_sink_writes_json_events() {
        let temp_dir = std::env::temp_dir();
        let log_path = temp_dir.join(format!("test-sudoclaw-{}.log", current_timestamp_ms()));

        let sink = SudoclawLogSink::with_path(&log_path).expect("sink should create file");
        sink.record(TelemetryEvent::SessionStarted {
            session_id: "test-session".to_string(),
            timestamp_ms: 1_234_567_890,
            version: "0.1.0".to_string(),
            cwd: "/test".to_string(),
            mode: "standalone".to_string(),
            model: "claude-sonnet-4-6".to_string(),
        });

        let contents = std::fs::read_to_string(&log_path).expect("log should be readable");
        assert!(contents.contains("\"event\":\"session_started\""));
        assert!(contents.contains("\"session_id\":\"test-session\""));
        assert!(contents.contains("\"model\":\"claude-sonnet-4-6\""));

        let _ = std::fs::remove_file(log_path);
    }

    #[test]
    fn format_log_entry_produces_valid_json() {
        let event = TelemetryEvent::HttpRequestStarted {
            session_id: "session-123".to_string(),
            request_id: "req_test-123".to_string(),
            attempt: 1,
            method: "POST".to_string(),
            path: "/v1/messages".to_string(),
            timestamp_ms: 1_234_567_890,
            attributes: Map::new(),
        };

        let entry = format_log_entry(&event);
        let json = serde_json::to_string(&entry).expect("should serialize to JSON");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("should be valid JSON");

        assert_eq!(parsed["level"], "info");
        assert_eq!(parsed["session_id"], "session-123");
        assert_eq!(parsed["event"], "request_started");
        assert_eq!(parsed["component"], "scode");
        assert_eq!(parsed["attributes"]["request_id"], "req_test-123");
    }

    #[test]
    fn request_bodies_are_logged_only_when_opted_in() {
        assert!(!super::bodies_enabled(None));
        for off in ["", "0", "false", "off"] {
            assert!(!super::bodies_enabled(Some(off)), "{off:?}");
        }
        assert!(super::bodies_enabled(Some("1")));
        assert!(super::bodies_enabled(Some("true")));
    }

    #[test]
    fn an_omitted_request_body_keeps_its_shape() {
        let body = serde_json::json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64000,
            "stream": true,
            "system": "a very long system prompt",
            "messages": [{"role": "user"}, {"role": "assistant"}, {"role": "user"}],
            "tools": [{"name": "bash"}],
        });
        let summary = super::omitted_request_body(&body);
        assert_eq!(summary["model"], "claude-opus-5-5");
        assert_eq!(summary["max_tokens"], 64000);
        assert_eq!(summary["messages_count"], 3);
        assert_eq!(summary["tools_count"], 1);
        assert!(summary.get("system").is_none());
        assert!(summary.get("messages").is_none());
        assert!(summary["omitted"]
            .as_str()
            .unwrap()
            .contains("SCODE_LOG_BODIES=1"));
    }
}
