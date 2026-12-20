use std::num::NonZeroU32;

use crate::error::ApiError;
use crate::types::{
    MessageDelta, MessageDeltaEvent, MessageResponse, MessageStartEvent, MessageStopEvent,
    StreamEvent,
};

#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    provider: Option<String>,
    model: Option<String>,
    capture_message_metadata: bool,
    message_metadata: Option<MessageMetadata>,
    message_started: bool,
    progress: ProviderProgress,
    pending_error: Option<ApiError>,
}

/// Record activity at frame arrival even when no new notice needs rendering.
#[derive(Debug, Default)]
struct ProviderProgress {
    sequence: u64,
    migration: Option<MigrationPosition>,
    observed_at: Option<tokio::time::Instant>,
}

#[derive(Clone, Copy, Debug)]
struct MigrationPosition {
    completed: u32,
    total: u32,
    restored: bool,
}

impl MigrationPosition {
    fn display_milestone(self) -> u64 {
        if self.restored {
            11
        } else {
            u64::from(self.completed) * 10 / u64::from(self.total)
        }
    }
}

impl ProviderProgress {
    fn observe_migration(&mut self, current: MigrationPosition) -> bool {
        let previous = self.migration;
        if let Some(previous) = previous {
            if previous.restored
                || current.total != previous.total
                || current.completed < previous.completed
            {
                return false;
            }
            if current.completed > previous.completed {
                self.observed_at = Some(tokio::time::Instant::now());
            }
        }
        self.migration = Some(current);
        previous.is_none_or(|p| current.display_milestone() > p.display_milestone())
    }

    fn observe_ping(&mut self, data: &[&str]) {
        #[derive(serde::Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Notice {
            Ping {
                #[serde(default)]
                sudoapi_sdk_progress: u64,
            },
        }
        let joined;
        let payload = match data {
            [] => return,
            [line] => *line,
            lines => {
                joined = lines.join("\n");
                &joined
            }
        };
        let Ok(Notice::Ping {
            sudoapi_sdk_progress,
        }) = serde_json::from_str(payload)
        else {
            return;
        };
        if sudoapi_sdk_progress > self.sequence {
            self.sequence = sudoapi_sdk_progress;
            self.observed_at = Some(tokio::time::Instant::now());
        }
    }
}

/// Provider diagnostics do not belong in the shared response/event contract.
/// Capture only this optional metadata at the existing JSON decode boundary.
#[derive(Debug)]
pub(crate) struct MessageMetadata {
    pub id: Option<String>,
    pub diagnostics: Option<serde_json::Value>,
    pub input_transformations: Option<serde_json::Value>,
}

impl MessageMetadata {
    #[inline]
    fn merge_into(mut self, destination: &mut Option<Self>) {
        if let Some(previous) = destination.take() {
            self.id = self.id.or(previous.id);
            self.diagnostics = self.diagnostics.or(previous.diagnostics);
            self.input_transformations = self
                .input_transformations
                .or(previous.input_transformations);
        }
        *destination = Some(self);
    }

    #[must_use]
    pub(crate) fn from_message(message: &serde_json::Value) -> Self {
        Self {
            id: message
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            diagnostics: message.get("diagnostics").cloned(),
            input_transformations: message.get("input_transformations").cloned(),
        }
    }
}

impl SseParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn with_message_metadata(mut self, enabled: bool) -> Self {
        self.capture_message_metadata = enabled;
        self
    }

    pub(crate) fn take_message_metadata(&mut self) -> Option<MessageMetadata> {
        self.message_metadata.take()
    }

    /// Attach the provider name and model to this parser so that JSON
    /// deserialization failures within streamed frames carry enough context
    /// for callers to understand which upstream produced the unparseable
    /// payload.
    #[must_use]
    pub fn with_context(mut self, provider: impl Into<String>, model: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self.model = Some(model.into());
        self
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<StreamEvent>, ApiError> {
        if let Some(error) = self.take_pending_error() {
            return Err(error);
        }
        self.buffer.extend_from_slice(chunk);
        if body_opens_as_json(&self.buffer) {
            // Not an SSE stream at all — an upstream that ignored
            // `stream: true` and is answering with one JSON object. Frame
            // splitting must not run over it: a blank line anywhere inside a
            // pretty-printed body would be read as a frame terminator and cut
            // the object in half. Hold everything for `finish`, which knows
            // how to read a whole body.
            return Ok(Vec::new());
        }
        let mut events = Vec::new();

        while let Some(frame) = self.next_frame() {
            let decoded = self.parse_frame_with_context(&frame).and_then(|event| {
                if let Some(event) = &event {
                    self.validate_message_start(event)?;
                }
                Ok(event)
            });
            match decoded {
                Ok(Some(event)) => {
                    crate::client::record_compaction_stream_event(&event)?;
                    events.push(event);
                }
                Ok(None) => {}
                Err(error) if events.is_empty() => return Err(error),
                Err(error) => {
                    // Deliver decoded events before the failure, even when both
                    // are in one chunk. Replay relies on seeing this prefix.
                    self.pending_error = Some(error);
                    break;
                }
            }
        }

        Ok(events)
    }

    pub(crate) fn last_provider_progress(&self) -> Option<tokio::time::Instant> {
        self.progress.observed_at
    }

    pub(crate) fn pending_bytes(&self) -> &[u8] {
        &self.buffer
    }

    #[inline]
    pub(crate) fn take_pending_error(&mut self) -> Option<ApiError> {
        self.pending_error.take()
    }

    #[inline]
    fn validate_message_start(&mut self, event: &StreamEvent) -> Result<(), ApiError> {
        if matches!(event, StreamEvent::MessageStart(_)) {
            if self.message_started {
                return Err(ApiError::InvalidSseFrame(
                    "multiple message_start events in one response; refusing to combine responses or replay partial progress",
                ));
            }
            self.message_started = true;
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<Vec<StreamEvent>, ApiError> {
        if let Some(error) = self.take_pending_error() {
            return Err(error);
        }
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }

        let trailing = std::mem::take(&mut self.buffer);
        let tail = String::from_utf8_lossy(&trailing);
        // A non-empty buffer at end-of-stream is a frame that never got its
        // `\n\n` terminator. Some servers legitimately omit the final blank
        // line, so a clean parse must still succeed. But when the tail cannot
        // be parsed it is a truncation, not a malformed model payload: report
        // it as a retryable IncompleteStream carrying the tail, never as a
        // JSON "failed to parse ... for model X" error that blames the model.
        match self.parse_frame_with_context(&tail) {
            Ok(Some(event)) => {
                self.validate_message_start(&event)?;
                Ok(vec![event])
            }
            // Nothing SSE-shaped and no error envelope. Before giving up on
            // the bytes, check whether they are a complete message the
            // upstream sent unframed.
            Ok(None) if unframed_body_was_truncated(tail.trim()) => {
                // Except when they are not complete: an unframed body that does
                // not parse as JSON at all was cut off mid-object. Nothing else
                // sees these bytes — `push` holds whole bodies for this method —
                // so an empty return here would drop a truncation silently.
                Err(ApiError::incomplete_stream(
                    self.provider.as_deref().unwrap_or("unknown"),
                    self.model.as_deref().unwrap_or("unknown"),
                    &tail,
                ))
            }
            Ok(None) => {
                let mut metadata = None;
                let events = non_sse_message_events(
                    tail.trim(),
                    self.capture_message_metadata.then_some(&mut metadata),
                )
                .unwrap_or_default();
                for event in &events {
                    self.validate_message_start(event)?;
                }
                if let Some(metadata) = metadata {
                    metadata.merge_into(&mut self.message_metadata);
                }
                Ok(events)
            }
            // An error envelope the upstream sent instead of a stream is a real
            // answer about a real problem — keep it. Rewriting it as a
            // truncation would mark a `400 invalid_request` retryable and
            // re-upload the whole conversation eight times to be told the same
            // thing. Reachable for any JSON body now that `push` holds those
            // back for this method rather than frame-splitting them.
            Err(error @ (ApiError::Api { .. } | ApiError::ProviderRefusal { .. })) => Err(error),
            // The tail did not parse. If it is the *start* of a terminal frame
            // (a `message_stop` — the last event Anthropic emits), the stream
            // reached its logical end and only the closing `}\n\n` bytes were
            // dropped by a proxy cutting the connection. That is a complete
            // message, not a truncated one: swallow it rather than forcing a
            // wasteful whole-turn retry (or a retry loop against a proxy that
            // keeps truncating the same terminal frame).
            Err(_) if tail_began_terminal_frame(&tail) => Ok(Vec::new()),
            Err(_) => Err(ApiError::incomplete_stream(
                self.provider.as_deref().unwrap_or("unknown"),
                self.model.as_deref().unwrap_or("unknown"),
                &tail,
            )),
        }
    }

    fn parse_frame_with_context(&mut self, frame: &str) -> Result<Option<StreamEvent>, ApiError> {
        let provider = self.provider.as_deref().unwrap_or("unknown");
        let model = self.model.as_deref().unwrap_or("unknown");
        let mut metadata = None;
        let event = parse_frame_with_metadata(
            frame,
            provider,
            model,
            self.capture_message_metadata.then_some(&mut metadata),
            self.message_started.then_some(&mut self.progress),
        )?;
        // An invalid second start must not replace the accepted message's
        // diagnostic identity before the caller surfaces the protocol error.
        if self.message_started && matches!(&event, Some(StreamEvent::MessageStart(_))) {
            return Ok(event);
        }
        if let Some(StreamEvent::HistoryMigration {
            completed,
            total,
            restored,
        }) = &event
        {
            if self.message_started
                || !self.progress.observe_migration(MigrationPosition {
                    completed: *completed,
                    total: *total,
                    restored: *restored,
                })
            {
                return Ok(None);
            }
        }
        if let Some(metadata) = metadata {
            metadata.merge_into(&mut self.message_metadata);
        }
        Ok(event)
    }

    fn next_frame(&mut self) -> Option<String> {
        let separator = self
            .buffer
            .windows(2)
            .position(|window| window == b"\n\n")
            .map(|position| (position, 2))
            .or_else(|| {
                self.buffer
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map(|position| (position, 4))
            })?;

        let (position, separator_len) = separator;
        let frame = self
            .buffer
            .drain(..position + separator_len)
            .collect::<Vec<_>>();
        let frame_len = frame.len().saturating_sub(separator_len);
        Some(String::from_utf8_lossy(&frame[..frame_len]).into_owned())
    }
}

pub fn parse_frame(frame: &str) -> Result<Option<StreamEvent>, ApiError> {
    parse_frame_with_provider(frame, "unknown", "unknown")
}

/// Whether the body starts with a JSON value rather than SSE framing.
///
/// An SSE stream's first non-whitespace bytes are always a field name
/// (`event:`, `data:`) or a comment (`:`), never `{` or `[`.
pub(crate) fn body_opens_as_json(buffer: &[u8]) -> bool {
    matches!(
        buffer.iter().find(|byte| !byte.is_ascii_whitespace()),
        Some(b'{' | b'[')
    )
}

/// Whether an unframed trailing body is a JSON value that got cut off.
///
/// `push` hands whole JSON bodies to `finish` untouched, so every body no
/// reader recognized arrives here for a verdict, and the two kinds need
/// opposite answers. A body that is not even valid JSON was cut off
/// mid-object — transient, worth one retry. A body that parses but is some
/// other object (a bare `{"detail": "..."}` from a proxy) is a complete answer
/// we do not understand; retrying that re-uploads the whole conversation eight
/// times to be told the same thing.
pub(crate) fn unframed_body_was_truncated(trimmed: &str) -> bool {
    body_opens_as_json(trimmed.as_bytes())
        && serde_json::from_str::<serde_json::Value>(trimmed).is_err()
}

/// Turn a complete `/v1/messages` JSON body into the events a stream would
/// have produced, for an upstream that ignored `stream: true` and answered
/// with the whole object.
///
/// The answer is already generated and already paid for. Dropping it — which
/// is what happened before, since the body matches no SSE frame — reported an
/// empty response to the caller, whose only recourse was to re-send the entire
/// conversation: a second upload, a second generation, and on this path in the
/// one request shape that a ~50s byte-quiet close kills.
///
/// Emits `message_start` (carrying the content, so consumers that read blocks
/// from it need no special case), then `message_delta` for the stop reason and
/// usage, then `message_stop` — so a consumer counting a completed message
/// sees one.
fn non_sse_message_events(
    trimmed: &str,
    metadata: Option<&mut Option<MessageMetadata>>,
) -> Option<Vec<StreamEvent>> {
    let raw = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
    // Require the discriminator rather than relying on a permissive
    // deserialize: every field of `MessageResponse` except `content` has a
    // default, so some unrelated JSON object would otherwise be accepted as an
    // empty assistant message and reported as a successful empty turn.
    if raw.get("type").and_then(serde_json::Value::as_str) != Some("message") {
        return None;
    }
    let observed = metadata
        .as_ref()
        .map(|_| MessageMetadata::from_message(&raw));
    let message = serde_json::from_value::<MessageResponse>(raw).ok()?;
    if let Some(destination) = metadata {
        *destination = observed;
    }
    if runtime::compaction_scope::is_active() && message.stop_reason.is_none() {
        if message.usage != crate::types::Usage::default() {
            runtime::compaction_scope::record_usage(message.usage.token_usage());
        }
        return None;
    }
    let delta = MessageDelta {
        stop_reason: message.stop_reason.clone(),
        stop_sequence: message.stop_sequence.clone(),
    };
    let usage = message.usage.clone();
    Some(vec![
        StreamEvent::MessageStart(MessageStartEvent { message }),
        StreamEvent::MessageDelta(MessageDeltaEvent { delta, usage }),
        StreamEvent::MessageStop(MessageStopEvent {}),
    ])
}

/// Whether an unparseable trailing frame is the *beginning* of a terminal
/// event — the last frame Anthropic emits (`message_stop`). Used by
/// [`SseParser::finish`] to distinguish a proxy dropping the closing bytes of
/// the final frame (the message is complete) from a mid-content truncation
/// (retryable). Matches on the SSE `event:` line and, as a fallback, the
/// leading `"type":"message_stop"` of the partial `data:` JSON, so it works
/// whether the cut landed before or after the event line.
fn tail_began_terminal_frame(tail: &str) -> bool {
    for line in tail.trim().lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("event:") {
            if name.trim() == "message_stop" {
                return true;
            }
        }
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim_start();
            // The JSON may be cut anywhere after the type; a prefix match is
            // enough to recognize the terminal event.
            if data.starts_with("{\"type\":\"message_stop\"")
                || data.starts_with("{ \"type\": \"message_stop\"")
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn parse_frame_with_provider(
    frame: &str,
    provider: &str,
    model: &str,
) -> Result<Option<StreamEvent>, ApiError> {
    parse_frame_with_metadata(frame, provider, model, None, None)
}

// Only recognized counters reach the UI. Ordinary keepalives stay silent.
fn history_migration_ping(lines: &[&str]) -> Option<StreamEvent> {
    #[derive(serde::Deserialize)]
    struct Ping {
        #[serde(rename = "type")]
        kind: String,
        sudoapi_history: Status,
    }
    #[derive(serde::Deserialize)]
    struct Status {
        phase: String,
        completed_turns: u32,
        total_turns: u32,
    }
    let ping: Ping = serde_json::from_str(&lines.join("\n")).ok()?;
    let Status {
        phase,
        completed_turns: completed,
        total_turns: total,
    } = ping.sudoapi_history;
    if ping.kind != "ping" || total == 0 || completed > total {
        return None;
    }
    let restored = match phase.as_str() {
        "replaying" => false,
        "history_restored" if completed == total => true,
        _ => return None,
    };
    Some(StreamEvent::HistoryMigration {
        completed,
        total,
        restored,
    })
}

fn parse_frame_with_metadata(
    frame: &str,
    provider: &str,
    model: &str,
    metadata: Option<&mut Option<MessageMetadata>>,
    progress: Option<&mut ProviderProgress>,
) -> Result<Option<StreamEvent>, ApiError> {
    let trimmed = frame.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut data_lines = Vec::new();
    let mut event_name: Option<&str> = None;

    for line in trimmed.lines() {
        if line.starts_with(':') {
            continue;
        }
        if let Some(name) = line.strip_prefix("event:") {
            event_name = Some(name.trim());
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }

    if matches!(event_name, Some("ping")) {
        if let Some(progress) = progress {
            progress.observe_ping(&data_lines);
            return Ok(None);
        }
        return Ok(history_migration_ping(&data_lines));
    }

    if data_lines.is_empty() {
        // No `data:` lines at all. If the frame is not even SSE-shaped the
        // server sent something else entirely (an HTML error page from a
        // proxy, or a bare JSON error body). Surface it instead of silently
        // dropping it — otherwise the user sees an empty response with no
        // hint of what went wrong.
        if event_name.is_none() {
            if let Ok(raw) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(error) = refusal_from_response(&raw, provider, model) {
                    return Err(error);
                }
            }
            if let Some(error) = detect_non_sse_error(trimmed) {
                return Err(error);
            }
        }
        return Ok(None);
    }

    let payload = data_lines.join("\n");
    if payload == "[DONE]" {
        return Ok(None);
    }

    let raw: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|error| ApiError::json_deserialize(provider, model, &payload, error))?;
    if let Some(error) = refusal_from_response(&raw, provider, model) {
        return Err(error);
    }
    if raw["type"] == "error" {
        if let Some(error) =
            decode_error(&raw, &payload, provider.eq_ignore_ascii_case("anthropic"))
        {
            return Err(error);
        }
    }
    let observed = metadata.as_ref().and_then(|_| match raw["type"].as_str() {
        Some("message_start") => Some(MessageMetadata::from_message(&raw["message"])),
        // A server fallback can update transformations at the end of a stream.
        Some("message_delta") if raw.get("input_transformations").is_some() => {
            Some(MessageMetadata::from_message(&raw))
        }
        _ => None,
    });
    let event = serde_json::from_value::<StreamEvent>(raw)
        .map_err(|error| ApiError::json_deserialize(provider, model, &payload, error))?;
    if let (Some(destination), Some(observed)) = (metadata, observed) {
        // One HTTP chunk may contain both start and final metadata. Retain the
        // message identity and cache diagnostics while accepting the final list.
        observed.merge_into(destination);
    }
    Ok(Some(event))
}

/// Recognize the protocol's stop reason, never prose that merely mentions a refusal.
/// Gate before converting to `StreamEvent`, which intentionally ignores `stop_details`.
pub(crate) fn refusal_from_response(
    raw: &serde_json::Value,
    provider: &str,
    model: &str,
) -> Option<ApiError> {
    let message = match raw["type"].as_str()? {
        "message_delta" => &raw["delta"],
        "message" => raw,
        _ => return None,
    };
    if message["stop_reason"] != "refusal" {
        return None;
    }
    let details = &message["stop_details"];
    Some(ApiError::ProviderRefusal {
        provider: provider.to_string(),
        model: model.to_string(),
        category: details["category"].as_str().map(str::to_string),
        explanation: details["explanation"].as_str().map(str::to_string),
        usage: raw
            .get("usage")
            .and_then(|usage| serde_json::from_value(usage.clone()).ok())
            .map(Box::new),
    })
}

/// Detect a response body that is not an SSE stream at all: an HTML error
/// page (misconfigured endpoint, proxy outage page) or a bare JSON error
/// envelope sent without SSE framing. Returns an error carrying a short body
/// snippet so the failure is visible to the user; returns `None` for
/// anything that still looks like benign SSE noise (comments, keep-alives).
pub(crate) fn detect_non_sse_error(trimmed: &str) -> Option<ApiError> {
    if trimmed.starts_with('<') {
        let snippet = crate::error::truncate_body_snippet(trimmed, 200);
        return Some(ApiError::Api {
            status: reqwest::StatusCode::BAD_GATEWAY,
            error_type: Some("invalid_response".to_string()),
            message: Some(format!(
                "provider returned HTML instead of an SSE stream (check the endpoint URL): {snippet}"
            )),
            request_id: None,
            body: snippet,
            retryable: false,
            suggested_action: Some("verify the API endpoint URL is correct".to_string()),
            retry_after: None,
        });
    }

    let raw = serde_json::from_str(trimmed).ok()?;
    decode_error(&raw, trimmed, false)
}

fn decode_error(raw: &serde_json::Value, body: &str, anthropic_stream: bool) -> Option<ApiError> {
    let err_obj = raw.get("error")?;
    let error_type = err_obj.get("type").and_then(serde_json::Value::as_str);
    let capacity_error = anthropic_stream
        && matches!(
            error_type,
            Some(
                "upstream_rate_limit"
                    | "rate_limit_error"
                    | "backend_busy"
                    | "gateway_concurrency_limit"
                    | "gateway_queue_full"
            )
        );
    let message = err_obj
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("provider returned an error instead of an SSE stream")
        .to_string();
    let status = err_obj
        .get("code")
        .and_then(serde_json::Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
        .and_then(|code| reqwest::StatusCode::from_u16(code).ok())
        .unwrap_or(if capacity_error {
            reqwest::StatusCode::TOO_MANY_REQUESTS
        } else {
            reqwest::StatusCode::BAD_GATEWAY
        });
    // The gateway can publish guidance in a terminal frame after HTTP headers
    // are committed. Keep the wire hint distinct from the shared replay guard.
    let interrupted_transport = anthropic_stream
        && matches!(
            (error_type, status),
            (
                Some("upstream_stream_interrupted"),
                reqwest::StatusCode::BAD_GATEWAY
            ) | (
                Some("upstream_stream_timeout" | "sdk_idle_timeout"),
                reqwest::StatusCode::GATEWAY_TIMEOUT
            )
        );
    let recoverable = interrupted_transport
        || (capacity_error && status == reqwest::StatusCode::TOO_MANY_REQUESTS);
    let retryable = recoverable
        && err_obj
            .get("should_retry")
            .and_then(serde_json::Value::as_bool)
            != Some(false);
    let retry_after = if retryable {
        err_obj
            .get("retry_after")
            .and_then(serde_json::Value::as_u64)
            .and_then(|seconds| u32::try_from(seconds).ok())
            .and_then(NonZeroU32::new)
    } else {
        None
    };
    Some(ApiError::Api {
        status,
        error_type: error_type.map(str::to_owned),
        message: Some(message),
        request_id: None,
        body: crate::error::truncate_body_snippet(body, 500),
        retryable,
        suggested_action: None,
        retry_after,
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_frame, SseParser};
    use crate::error::ApiError;
    use crate::types::{ContentBlockDelta, MessageDelta, OutputContentBlock, StreamEvent, Usage};

    /// An upstream that ignores `stream: true` and answers with the whole
    /// message body. The answer is complete and already paid for; matching no
    /// frame and reporting nothing left the caller re-sending the entire
    /// conversation to get a reply it had already received.
    #[test]
    fn a_whole_message_body_sent_instead_of_a_stream_becomes_events() {
        let body = concat!(
            "{\"id\":\"msg_json\",\"type\":\"message\",\"role\":\"assistant\",",
            "\"content\":[{\"type\":\"text\",\"text\":\"Hello\"}],",
            "\"model\":\"claude-sonnet-4-6\",\"stop_reason\":\"end_turn\",\"stop_sequence\":null,",
            "\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":7,\"output_tokens\":3}}"
        );

        let mut parser = SseParser::new();
        assert!(
            parser
                .push(body.as_bytes())
                .expect("a whole body is not an error")
                .is_empty(),
            "an unframed body cannot be read until the stream ends"
        );
        let events = parser.finish().expect("a complete body should parse");

        assert_eq!(events.len(), 3, "{events:?}");
        match &events[0] {
            StreamEvent::MessageStart(start) => {
                assert_eq!(start.message.id, "msg_json");
                assert_eq!(
                    start.message.content,
                    vec![OutputContentBlock::Text {
                        text: "Hello".to_string(),
                    }]
                );
                assert_eq!(start.message.usage.cache_read_input_tokens, 7);
            }
            other => panic!("expected message_start, got {other:?}"),
        }
        match &events[1] {
            StreamEvent::MessageDelta(delta) => {
                assert_eq!(delta.delta.stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(delta.usage.input_tokens, 11);
            }
            other => panic!("expected message_delta, got {other:?}"),
        }
        assert!(
            matches!(events[2], StreamEvent::MessageStop(_)),
            "a consumer waiting for message_stop has to see one: {:?}",
            events[2]
        );
    }

    /// The other thing an upstream answers a streaming request with: an error
    /// envelope, unframed. Holding JSON bodies back for `finish` routed these
    /// through the arm that rewrites an unparseable tail as a truncation, which
    /// would mark a `400` retryable and re-upload the whole conversation eight
    /// times to be told the same thing.
    #[test]
    fn an_unframed_error_body_surfaces_the_error_not_a_truncation() {
        let body = concat!(
            "{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",",
            "\"message\":\"prompt is too long\",\"code\":400}}"
        );

        let mut parser = SseParser::new().with_context("anthropic", "claude-sonnet-4-6");
        assert_eq!(
            parser.push(body.as_bytes()).expect("held back"),
            [] as [crate::types::StreamEvent; 0]
        );

        let error = parser.finish().expect_err("an error body is an error");

        match error {
            ApiError::Api {
                status,
                message,
                retryable,
                ..
            } => {
                assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
                assert_eq!(message.as_deref(), Some("prompt is too long"));
                assert!(!retryable, "a 400 must not be retried");
            }
            other => panic!("expected the upstream's error, got {other:?}"),
        }
    }

    /// A blank line inside a pretty-printed body is not a frame terminator.
    /// Splitting on it would cut the object in half and lose the answer.
    #[test]
    fn a_pretty_printed_body_is_not_shredded_by_frame_splitting() {
        let body = concat!(
            "{\n  \"id\": \"msg_pretty\",\n  \"type\": \"message\",\n\n",
            "  \"role\": \"assistant\",\n",
            "  \"content\": [{\"type\": \"text\", \"text\": \"Hi\"}],\n",
            "  \"model\": \"m\",\n  \"usage\": {\"output_tokens\": 2}\n}"
        );
        let (head, tail) = body.split_at(40);

        let mut parser = SseParser::new();
        assert_eq!(
            parser.push(head.as_bytes()).expect("head"),
            [] as [crate::types::StreamEvent; 0]
        );
        assert_eq!(
            parser.push(tail.as_bytes()).expect("tail"),
            [] as [crate::types::StreamEvent; 0]
        );
        let events = parser.finish().expect("a complete body should parse");

        assert_eq!(events.len(), 3, "{events:?}");
        match &events[0] {
            StreamEvent::MessageStart(start) => assert_eq!(
                start.message.content,
                vec![OutputContentBlock::Text {
                    text: "Hi".to_string(),
                }]
            ),
            other => panic!("expected message_start, got {other:?}"),
        }
    }

    /// Holding an unframed body back until the stream ends must not swallow an
    /// error body: reporting that as an empty success is how a failed turn
    /// becomes a silently empty answer.
    #[test]
    fn an_unframed_error_envelope_is_still_reported_as_an_error() {
        let body =
            "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}";
        let mut parser = SseParser::new();

        let error = match parser.push(body.as_bytes()) {
            Err(error) => error,
            Ok(events) => {
                assert!(events.is_empty(), "{events:?}");
                parser
                    .finish()
                    .expect_err("an error body must not read as a successful empty turn")
            }
        };

        assert!(
            format!("{error}").contains("Overloaded"),
            "the error has to name the upstream's reason: {error:?}"
        );
    }

    /// Only a body that says it is a message becomes one. Every field of a
    /// message response except `content` has a serde default, so a permissive
    /// parse would turn unrelated JSON into a successful empty turn.
    #[test]
    fn an_unrelated_json_object_does_not_become_an_empty_message() {
        let mut parser = SseParser::new();
        parser
            .push(b"{\"detail\":\"not found\"}")
            .expect("push should not error");

        assert!(
            parser
                .finish()
                .expect("no error envelope, no message")
                .is_empty(),
            "an unrecognized body must stay unrecognized, not be invented into a reply"
        );
    }

    /// The other half of that rule: a body cut off mid-object is *not* a
    /// complete answer, and `finish` is the only place it can be noticed —
    /// `push` holds whole JSON bodies back, so nothing else ever sees these
    /// bytes. Reporting empty here would turn a truncation into a successful
    /// empty turn.
    #[test]
    fn a_truncated_unframed_body_is_reported_as_an_incomplete_stream() {
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        parser
            .push(b"{\"type\":\"message\",\"content\":[{\"type\":\"text\",\"text\":\"half a re")
            .expect("push should not error");

        let err = parser
            .finish()
            .expect_err("a truncated body must not read as a successful empty turn");

        assert!(
            matches!(err, ApiError::IncompleteStream { .. }),
            "expected IncompleteStream, got: {err:?}"
        );
        assert!(err.is_retryable(), "a truncation is transient");
    }

    #[test]
    fn parses_single_frame() {
        let frame = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Hi\"}}\n\n"
        );

        let event = parse_frame(frame).expect("frame should parse");
        assert_eq!(
            event,
            Some(StreamEvent::ContentBlockStart(
                crate::types::ContentBlockStartEvent {
                    index: 0,
                    content_block: OutputContentBlock::Text {
                        text: "Hi".to_string(),
                    },
                },
            ))
        );
    }

    #[test]
    fn parses_chunked_stream() {
        let mut parser = SseParser::new();
        let first = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel";
        let second = b"lo\"}}\n\n";

        assert_eq!(
            parser.push(first).expect("first chunk should buffer"),
            [] as [crate::types::StreamEvent; 0]
        );
        let events = parser.push(second).expect("second chunk should parse");

        assert_eq!(
            events,
            vec![StreamEvent::ContentBlockDelta(
                crate::types::ContentBlockDeltaEvent {
                    index: 0,
                    delta: ContentBlockDelta::TextDelta {
                        text: "Hello".to_string(),
                    },
                }
            )]
        );
    }

    #[test]
    fn progress_pings_follow_the_message_start_boundary() {
        let mut parser = SseParser::new();
        let migration = br#"event: ping
data: {"type":"ping","sudoapi_history":{"phase":"history_restored","completed_turns":2,"total_turns":2}}

"#;
        let generation = br#"event: ping
data: {"type":"ping","sudoapi_sdk_progress":7}

"#;
        let start = br#"event: message_start
data: {"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"test","stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}

"#;
        assert_eq!(parser.push(generation).unwrap(), [] as [StreamEvent; 0]);
        assert!(parser.last_provider_progress().is_none());
        assert!(matches!(
            parser.push(migration).unwrap().as_slice(),
            [StreamEvent::HistoryMigration { restored: true, .. }]
        ));
        assert!(matches!(
            parser.push(start).unwrap().as_slice(),
            [StreamEvent::MessageStart(_)]
        ));
        assert_eq!(parser.push(migration).unwrap(), [] as [StreamEvent; 0]);
        assert!(parser.last_provider_progress().is_none());
        assert_eq!(parser.push(generation).unwrap(), [] as [StreamEvent; 0]);
        assert!(parser.last_provider_progress().is_some());
    }

    #[test]
    fn restore_activity_between_visible_milestones_renews_idle_only_on_advance() {
        let mut parser = SseParser::new();
        let frame = |completed, total| {
            format!(
                "event: ping\ndata: {}\n\n",
                serde_json::json!({
                    "type":"ping","sudoapi_history":{"phase":"replaying","completed_turns":completed,"total_turns":total}
                })
            )
        };
        let first = parser.push(frame(0, 800).as_bytes()).unwrap();
        assert!(matches!(
            first.as_slice(),
            [StreamEvent::HistoryMigration { completed: 0, .. }]
        ));
        assert!(parser.last_provider_progress().is_none());
        assert_eq!(
            parser.push(frame(1, 800).as_bytes()).unwrap(),
            [] as [StreamEvent; 0]
        );
        let advanced = parser.last_provider_progress().expect("one replayed turn");
        for (completed, total) in [(1, 800), (0, 800), (2, 801)] {
            assert_eq!(
                parser.push(frame(completed, total).as_bytes()).unwrap(),
                [] as [StreamEvent; 0]
            );
            assert_eq!(parser.last_provider_progress(), Some(advanced));
        }
    }

    #[test]
    fn ignores_ping_and_done() {
        let mut parser = SseParser::new();
        let payload = concat!(
            ": keepalive\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
            "data: [DONE]\n\n"
        );

        let events = parser
            .push(payload.as_bytes())
            .expect("parser should succeed");
        assert_eq!(
            events,
            vec![
                StreamEvent::MessageDelta(crate::types::MessageDeltaEvent {
                    delta: MessageDelta {
                        stop_reason: Some("tool_use".to_string()),
                        stop_sequence: None,
                    },
                    usage: Usage {
                        input_tokens: 1,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                        output_tokens: 2,
                        ..Usage::default()
                    },
                }),
                StreamEvent::MessageStop(crate::types::MessageStopEvent {}),
            ]
        );
    }

    #[test]
    fn ignores_data_less_event_frames() {
        let frame = "event: ping\n\n";
        let event = parse_frame(frame).expect("frame without data should be ignored");
        assert_eq!(event, None);
    }

    #[test]
    fn parses_split_json_across_data_lines() {
        let frame = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\n",
            "data: \"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n"
        );

        let event = parse_frame(frame).expect("frame should parse");
        assert_eq!(
            event,
            Some(StreamEvent::ContentBlockDelta(
                crate::types::ContentBlockDeltaEvent {
                    index: 0,
                    delta: ContentBlockDelta::TextDelta {
                        text: "Hello".to_string(),
                    },
                }
            ))
        );
    }

    #[test]
    fn parses_thinking_content_block_start() {
        let frame = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":null}}\n\n"
        );

        let event = parse_frame(frame).expect("frame should parse");
        assert_eq!(
            event,
            Some(StreamEvent::ContentBlockStart(
                crate::types::ContentBlockStartEvent {
                    index: 0,
                    content_block: OutputContentBlock::Thinking {
                        thinking: String::new(),
                        signature: None,
                    },
                },
            ))
        );
    }

    #[test]
    fn parses_thinking_related_deltas() {
        let thinking = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"step 1\"}}\n\n"
        );
        let signature = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_123\"}}\n\n"
        );

        let thinking_event = parse_frame(thinking).expect("thinking delta should parse");
        let signature_event = parse_frame(signature).expect("signature delta should parse");

        assert_eq!(
            thinking_event,
            Some(StreamEvent::ContentBlockDelta(
                crate::types::ContentBlockDeltaEvent {
                    index: 0,
                    delta: ContentBlockDelta::ThinkingDelta {
                        thinking: "step 1".to_string(),
                    },
                }
            ))
        );
        assert_eq!(
            signature_event,
            Some(StreamEvent::ContentBlockDelta(
                crate::types::ContentBlockDeltaEvent {
                    index: 0,
                    delta: ContentBlockDelta::SignatureDelta {
                        signature: "sig_123".to_string(),
                    },
                }
            ))
        );
    }

    #[test]
    fn given_message_delta_frame_with_empty_usage_when_parsed_then_usage_defaults_to_zero() {
        // given
        let frame = concat!(
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{}}\n\n"
        );

        // when
        let event = parse_frame(frame).expect("frame should parse");

        // then
        assert_eq!(
            event,
            Some(StreamEvent::MessageDelta(crate::types::MessageDeltaEvent {
                delta: MessageDelta {
                    stop_reason: Some("end_turn".to_string()),
                    stop_sequence: None,
                },
                usage: Usage::default(),
            }))
        );
    }

    #[test]
    fn finish_on_truncated_frame_reports_incomplete_stream_not_json_error() {
        // A stream that ends mid-frame (no terminating blank line, partial
        // JSON) is a transport truncation. finish() must surface it as a
        // retryable IncompleteStream naming the truncation — never as a JSON
        // parse error "for model X" that blames the model.
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        let partial = b"event: content_block_delta\ndata: {\"type\":\"content_block_del";
        assert_eq!(
            parser.push(partial).expect("partial buffers"),
            [] as [crate::types::StreamEvent; 0]
        );

        let err = parser.finish().expect_err("truncated tail must error");
        assert!(
            matches!(err, ApiError::IncompleteStream { .. }),
            "expected IncompleteStream, got: {err:?}"
        );
        assert!(err.is_retryable(), "a truncated stream must be retryable");
        let rendered = err.to_string();
        assert!(
            rendered.contains("ended mid-frame") && rendered.contains("claude-opus-5"),
            "message should name the truncation and model: {rendered}"
        );
        assert!(
            !rendered.contains("failed to parse"),
            "must not render as a JSON parse failure: {rendered}"
        );
    }

    #[test]
    fn finish_parses_a_final_frame_missing_its_trailing_blank_line() {
        // Some servers omit the final `\n\n`. A complete-but-unterminated last
        // frame must still parse cleanly (not be misclassified as truncated).
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        let whole = b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{}}";
        assert_eq!(
            parser.push(whole).expect("buffers, no terminator yet"),
            [] as [crate::types::StreamEvent; 0]
        );

        let events = parser
            .finish()
            .expect("unterminated final frame still parses");
        assert_eq!(events.len(), 1, "the final frame should yield its event");
    }

    #[test]
    fn finish_swallows_a_truncated_message_stop_frame() {
        // Real incident: a proxy cut the connection right after the terminal
        // `message_stop` event, leaving `event: message_stop\ndata: {"type":"m`
        // in the buffer. The message is logically complete — only the closing
        // bytes were dropped — so finish() must NOT surface a retryable
        // IncompleteStream (which forces a wasteful whole-turn retry, or loops
        // against a proxy that keeps truncating the same terminal frame).
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        let partial = b"event: message_stop\ndata: {\"type\":\"m";
        assert_eq!(
            parser.push(partial).expect("partial buffers"),
            [] as [crate::types::StreamEvent; 0]
        );

        let events = parser
            .finish()
            .expect("a truncated terminal frame is a complete message, not an error");
        assert!(
            events.is_empty(),
            "no event is emitted from the dropped closing bytes"
        );
    }

    #[test]
    fn finish_swallows_truncated_message_stop_even_before_the_event_line() {
        // Same completion signal, but the cut landed inside the data JSON with
        // no preceding event line survived — the `"type":"message_stop"` prefix
        // alone must still be recognized as the terminal frame.
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        let partial = b"data: {\"type\":\"message_stop\"";
        assert_eq!(
            parser.push(partial).expect("partial buffers"),
            [] as [crate::types::StreamEvent; 0]
        );

        let events = parser.finish().expect("terminal frame is complete");
        assert_eq!(events, [] as [crate::types::StreamEvent; 0]);
    }

    #[test]
    fn finish_still_errors_on_a_truncated_content_frame() {
        // A mid-content truncation (not a terminal frame) is a real transport
        // failure and must remain a retryable IncompleteStream.
        let mut parser = SseParser::new().with_context("anthropic", "claude-opus-5");
        let partial = b"event: content_block_delta\ndata: {\"type\":\"content_block_del";
        assert_eq!(
            parser.push(partial).expect("partial buffers"),
            [] as [crate::types::StreamEvent; 0]
        );

        let err = parser
            .finish()
            .expect_err("a truncated content frame must still error");
        assert!(matches!(err, ApiError::IncompleteStream { .. }));
        assert!(err.is_retryable());
    }
}
