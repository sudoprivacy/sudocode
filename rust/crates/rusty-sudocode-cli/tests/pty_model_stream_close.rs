//! Exercise real CLI failures from interrupted, empty, refused or rejected requests.
mod common;
#[path = "support/request_evidence.rs"]
mod request_evidence;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::TestEnv;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy)]
enum ResponseKind {
    Interrupted,
    HistoryMigration,
    Complete,
    BufferedComplete,
    StopReasonOnly,
    DelayedTerminal,
    StopReasonKeepAlive,
    EmptyThenComplete,
    AlwaysEmpty,
    EmptyThinkingThenComplete,
    AlwaysEmptyThinking,
    InvalidRequestWithStatusDigits,
    MissingModel,
    MissingModelUnavailable,
    MissingModelCodeUnavailable,
    MissingModelCodeOnlyUnavailable,
    OverloadedThenComplete,
    RateLimitedWithoutRetry,
    StreamRateLimit(StreamRateLimit),
    RefusedStream,
    RefusedJson,
    RefusedAfterText,
    RefusedTail,
    UsageAtStart,
    ChatDoneKeepAlive,
    ChatTotalOnly,
    ResponsesDoneKeepAlive,
    NativeHeartbeat,
    NativeThinkingDrop,
    NativeThinkingEof,
    ChatHeartbeat,
    ChatAnnotations,
    ResponsesHeartbeat,
    AlwaysHeartbeat,
    HeartbeatAfterOverload,
    NativeHeartbeatEofAfterOverload,
    ToolThenHeartbeat,
    ToolThenSlowStart,
    ToolThenEmptyThenComplete,
    NativePartial,
    ChatPartial,
    ResponsesPartial,
    NativeDropThenContinue,
    NativeGatewayInterruptedThenContinue {
        error_type: &'static str,
        status: u16,
    },
    ChatDropThenContinue,
    ResponsesDropThenContinue,
    ToolThenDrop,
    NativeSlow,
    NativeDeferredOutput,
    ChatSlow,
    ResponsesSlow,
    FiniteHeartbeat,
    SignedCapture,
    CaptureDistinct,
    GeminiCapture,
    CapturePaced,
    CaptureBurst,
    CaptureIdleGaps,
    SplicedAttempts,
    RetryUsageComplete,
}

#[derive(Clone, Copy, Debug)]
enum StreamRateLimit {
    AfterHeartbeats,
    AfterHistoryRestore,
    AfterMessageStart,
    WithRetryAfter,
    WithoutRetry,
    WithFrameDelay,
    WithFrameVeto,
    BillingQuota,
    AfterOutput,
    Repeated,
}

impl ResponseKind {
    const fn api_format(self) -> Option<&'static str> {
        match self {
            Self::ChatDoneKeepAlive
            | Self::ChatTotalOnly
            | Self::MissingModelCodeUnavailable
            | Self::ChatHeartbeat
            | Self::ChatAnnotations
            | Self::HeartbeatAfterOverload
            | Self::ChatPartial
            | Self::ChatDropThenContinue
            | Self::ChatSlow => Some("openai-completions"),
            Self::ResponsesDoneKeepAlive
            | Self::ResponsesHeartbeat
            | Self::ResponsesPartial
            | Self::ResponsesDropThenContinue
            | Self::ResponsesSlow => Some("openai-responses"),
            _ => None,
        }
    }

    const fn drops_once(self) -> bool {
        matches!(
            self,
            Self::NativeDropThenContinue
                | Self::NativeGatewayInterruptedThenContinue { .. }
                | Self::ChatDropThenContinue
                | Self::ResponsesDropThenContinue
                | Self::ToolThenDrop
        )
    }

    fn terminal_stream_error(self, index: usize) -> Option<String> {
        let (Self::NativeGatewayInterruptedThenContinue { error_type, status }, 0) = (self, index)
        else {
            return None;
        };
        Some(format!(
            "event: error\ndata: {}\n\n",
            json!({"type":"error","error":{
                "type":error_type,"code":status,
                "message":"The upstream Claude stream ended before message_stop."
            }})
        ))
    }

    const fn is_refused(self) -> bool {
        matches!(
            self,
            Self::RefusedStream | Self::RefusedJson | Self::RefusedAfterText | Self::RefusedTail
        )
    }
}

#[derive(Default)]
struct RoutingHeaders {
    session_ids: Vec<String>,
    request_ids: Vec<String>,
}

struct StreamProvider {
    url: String,
    stopped: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    terminal_connection_state: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<Value>>>,
    routing_headers: Arc<Mutex<Vec<RoutingHeaders>>>,
    capture_release: Arc<AtomicUsize>,
    disconnect: Option<Arc<BodyDisconnect>>,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, Default)]
enum BodyFailure {
    #[default]
    Reset,
    PrematureEof,
}

#[derive(Default)]
struct BodyDisconnect {
    failure: BodyFailure,
    ready: AtomicBool,
    fired: AtomicBool,
}

fn peer_closed(socket: &TcpStream) -> bool {
    match socket.peek(&mut [0]) {
        Ok(0) => true,
        Err(error) => !matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        _ => false,
    }
}

impl StreamProvider {
    fn new(kind: ResponseKind) -> Self {
        Self::with_disconnect(kind, None)
    }

    fn disconnecting(kind: ResponseKind, failure: BodyFailure) -> Self {
        Self::with_disconnect(
            kind,
            Some(Arc::new(BodyDisconnect {
                failure,
                ..BodyDisconnect::default()
            })),
        )
    }

    fn with_disconnect(kind: ResponseKind, disconnect: Option<Arc<BodyDisconnect>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        // 0: not checked yet; 1: connected when terminal tail is sent; 2: closed.
        let terminal_connection_state = Arc::new(AtomicUsize::new(0));
        let terminal_state = terminal_connection_state.clone();
        let stop = stopped.clone();
        let count = requests.clone();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let captured = bodies.clone();
        let routing_headers = Arc::new(Mutex::new(Vec::new()));
        let captured_headers = routing_headers.clone();
        let capture_release = Arc::new(AtomicUsize::new(0));
        let release = Arc::clone(&capture_release);
        let wire_disconnect = disconnect.clone();
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let Some((first, body, headers)) = read_stream_request(&mut socket) else {
                    continue;
                };
                if !first.starts_with("POST ") {
                    let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}");
                    continue;
                }
                let index = count.fetch_add(1, Ordering::SeqCst);
                captured_headers.lock().unwrap().push(headers);
                let request: Value = serde_json::from_slice(&body).unwrap();
                if !matches!(
                    kind,
                    ResponseKind::GeminiCapture | ResponseKind::BufferedComplete
                ) {
                    assert_eq!(request["stream"], true);
                }
                captured.lock().unwrap().push(request.clone());
                if matches!(kind, ResponseKind::BufferedComplete) {
                    let body = json!({
                        "type": "message", "id": "buffered-message", "role": "assistant",
                        "model": "sonnet", "content": [{"type": "text", "text": "Buffered response verified."}],
                        "stop_reason": "end_turn", "stop_sequence": null,
                        "usage": {"input_tokens": 12, "output_tokens": 4}
                    }).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes());
                    continue;
                }
                if liveness_response(&mut socket, kind, index, &stop, wire_disconnect.as_deref()) {
                    continue;
                }
                if let Some(response) = error_response(kind, index) {
                    let _ = socket.write_all(response.as_bytes());
                    continue;
                }
                let body = stream_body_for(kind, index);
                // Promise bytes that never arrive: reqwest must raise a body
                // read error, instead of accepting ordinary clean HTTP EOF.
                let missing = if matches!(
                    kind,
                    ResponseKind::Interrupted
                        | ResponseKind::Complete
                        | ResponseKind::StopReasonKeepAlive
                        | ResponseKind::ChatDoneKeepAlive
                        | ResponseKind::ChatTotalOnly
                        | ResponseKind::ResponsesDoneKeepAlive
                ) {
                    128
                } else {
                    0
                };
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len() + missing);
                write_stream_response(
                    &mut socket,
                    kind,
                    &response,
                    &terminal_state,
                    &stop,
                    &release,
                );
            }
        });
        Self {
            url,
            stopped,
            requests,
            terminal_connection_state,
            bodies,
            routing_headers,
            capture_release,
            disconnect,
            worker: Some(worker),
        }
    }
}

impl Drop for StreamProvider {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn error_response(kind: ResponseKind, index: usize) -> Option<String> {
    if let ResponseKind::StreamRateLimit(case) = kind {
        return stream_rate_limit_response(case, index);
    }
    let (status, error) = match kind {
        ResponseKind::MissingModel => (
            "404 Not Found",
            json!({"type":"invalid_request_error","message":"selected deployment absent"}),
        ),
        ResponseKind::InvalidRequestWithStatusDigits => (
            "400 Bad Request",
            json!({"type":"invalid_request_error","message":"invalid max_tokens; diagnostic id: 404-429-502-503"}),
        ),
        ResponseKind::MissingModelUnavailable => (
            "503 Service Unavailable",
            json!({"type":"model_not_found","message":"selected model is not available"}),
        ),
        ResponseKind::MissingModelCodeUnavailable => (
            "503 Service Unavailable",
            json!({"type":"invalid_request_error","code":"model_not_found","message":"selected model is not available"}),
        ),
        ResponseKind::MissingModelCodeOnlyUnavailable => (
            "503 Service Unavailable",
            json!({"code":"model_not_found","message":"selected model is not available"}),
        ),
        ResponseKind::OverloadedThenComplete if index == 0 => (
            "503 Service Unavailable",
            json!({"type":"overloaded_error","message":"Please retry after a brief wait"}),
        ),
        ResponseKind::RateLimitedWithoutRetry if index == 0 => (
            "429 Too Many Requests",
            json!({"type":"rate_limit_error","message":"Capacity unavailable for this request"}),
        ),
        _ => return None,
    };
    let retry_headers = if matches!(kind, ResponseKind::RateLimitedWithoutRetry) {
        "X-Should-Retry: false\r\nRetry-After: 1\r\n"
    } else {
        ""
    };
    let body = json!({"error":error}).to_string();
    Some(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nRequest-Id: req_provider_error\r\n{retry_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
}

fn stream_rate_limit_response(case: StreamRateLimit, index: usize) -> Option<String> {
    if index > 0 && !matches!(case, StreamRateLimit::Repeated) {
        if matches!(case, StreamRateLimit::AfterOutput) {
            let continuation = response_body(true, false)
                .replace("STREAM_BODY_VERIFIED", "CONTINUED_AFTER_RATE_LIMIT");
            return Some(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{continuation}",
                continuation.len()
            ));
        }
        return None;
    }
    let mut body = if matches!(
        case,
        StreamRateLimit::AfterMessageStart | StreamRateLimit::AfterOutput
    ) {
        // The initial content and failure are deliberately sent in one write.
        response_body(false, matches!(case, StreamRateLimit::AfterMessageStart))
    } else {
        "event: ping\ndata: {\"type\":\"ping\"}\n\nevent: ping\ndata: {\"type\":\"ping\"}\n\n"
            .to_owned()
    };
    let message = "Capacity unavailable for this stream";
    if matches!(case, StreamRateLimit::AfterHistoryRestore) {
        for (phase, completed) in [("replaying", 325), ("history_restored", 326)] {
            mock_anthropic_service::append_sse(
                &mut body,
                "ping",
                json!({"type":"ping","sudoapi_history":{
                    "phase":phase,"completed_turns":completed,"total_turns":326
                }}),
            );
        }
    }
    let error = match case {
        StreamRateLimit::WithRetryAfter => json!({"type":"rate_limit_error","message":message}),
        StreamRateLimit::WithFrameDelay | StreamRateLimit::AfterOutput => {
            json!({"type":"upstream_rate_limit","code":429,"message":message,"retry_after":2})
        }
        StreamRateLimit::WithFrameVeto => {
            json!({"type":"upstream_rate_limit","code":429,"message":message,"should_retry":false})
        }
        StreamRateLimit::BillingQuota => {
            json!({"type":"rate_limit_exceeded","code":429,"message":message})
        }
        _ => json!({"type":"upstream_rate_limit","code":429,"message":message}),
    };
    mock_anthropic_service::append_sse(&mut body, "error", json!({"type":"error","error":error}));
    let headers = match case {
        StreamRateLimit::WithRetryAfter => "Retry-After: 2\r\n",
        StreamRateLimit::WithoutRetry => "X-Should-Retry: false\r\n",
        _ => "",
    };
    Some(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
}

fn response_body(terminal: bool, empty: bool) -> String {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"body-close","type":"message","role":"assistant","model":"sonnet","content":[],"usage":{"input_tokens":12,"output_tokens":0}}}),
    ];
    if !empty {
        events.extend([
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"STREAM_BODY_VERIFIED"}}),
        ]);
        if terminal {
            events.push(json!({"type":"content_block_stop","index":0}));
        }
    }
    if terminal {
        events.extend([
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens": if empty { 0 } else { 8 }}}),
            json!({"type":"message_stop"}),
        ]);
    }
    let mut body = String::new();
    for event in events {
        write!(
            &mut body,
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        )
        .unwrap();
    }
    body
}

const CAPTURE_TEXT: &str = "STREAM_BODY_VERIFIED\n\ncourse\n\nI will inspect the profile.";

#[inline]
fn padded_capture_body(label: &str, repetitions: usize) -> String {
    let mut body = response_body(true, false);
    let marker = body.find("event: message_delta").unwrap();
    let padding = format!(": {}\n\n", label.repeat(56)).repeat(repetitions);
    body.insert_str(marker, &padding);
    body
}

fn signed_capture_body() -> String {
    let body = response_body(true, false)
        .replace("\"index\":0", "\"index\":1")
        .replace(
            "STREAM_BODY_VERIFIED",
            "STREAM_BODY_VERIFIED\\n\\ncourse\\n\\nI will inspect the profile.",
        );
    let split = body.find("event: content_block_start").unwrap();
    let mut prefix = body[..split].to_string();
    prefix.push_str(": diagnostic heartbeat\r\n\r\n");
    for event in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"诊断 reasoning"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"diagnostic-signature"}}),
        json!({"type":"content_block_stop","index":0}),
    ] {
        write!(
            &mut prefix,
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        )
        .unwrap();
    }
    prefix.push_str(&body[split..]);
    prefix
}

fn assert_capture_session(path: &std::path::Path, expected: usize) {
    let session = runtime::Session::load_from_path(path).unwrap();
    let assistants: Vec<_> = session
        .messages()
        .iter()
        .filter(|message| message.role == runtime::MessageRole::Assistant)
        .collect();
    assert_eq!(assistants.len(), expected);
    for message in assistants {
        assert!(message.blocks.iter().any(|block| matches!(block,
            runtime::ContentBlock::Text { text } if text == CAPTURE_TEXT)));
        assert!(message.blocks.iter().any(|block| matches!(block,
            runtime::ContentBlock::Thinking { thinking, signature }
            if thinking == "诊断 reasoning" && signature.as_deref() == Some("diagnostic-signature"))));
    }
}

fn assert_raw_capture_files(directory: &std::path::Path, expected: usize, log: &std::path::Path) {
    let sse: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "gz"))
        .collect();
    assert_eq!(sse.len(), expected);
    let events: Vec<Value> = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for path in sse {
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&path).unwrap())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(
            decoded,
            signed_capture_body().as_bytes(),
            "retain exact body bytes including heartbeat, UTF-8 and separate signed blocks"
        );
        let metadata: Value = serde_json::from_slice(
            &std::fs::read(path.with_extension("").with_extension("json")).unwrap(),
        )
        .unwrap();
        assert!(
            matches!(
                metadata["end_reason"].as_str(),
                Some("http_eof" | "body_reader_dropped")
            ),
            "response capture was not finalized: {metadata}"
        );
        assert_eq!(metadata["gzip_complete"], true);
        assert_eq!(metadata["saved_all_observed_bytes"], true);
        assert!(events.iter().any(|event| event["event"] == "request_debug"
            && event["attributes"]["request_id"] == metadata["response"]["request_id"]));
    }
}

#[test]
fn raw_stream_capture_preserves_signed_content_through_resume() {
    let env = TestEnv::new("raw-stream-resume");
    if env.is_live() {
        return;
    } // Deliberately fragmented protocol fixture.
    let provider = StreamProvider::new(ResponseKind::SignedCapture);
    configure_peer(&env, &provider, ResponseKind::SignedCapture);
    let log = env.workspace_root().join("capture-events.jsonl");
    let variables = [
        ("SCODE_LOG_BODIES", "1"),
        ("SCODE_LOG_PATH", log.to_str().unwrap()),
    ];
    let mut cli = env.spawn_with_env(&["--print", "Report the stream result"], &variables);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let screen = common::expect_screen(
        &cli,
        |screen| screen.contains("STREAM_BODY_VERIFIED"),
        env.timeout(),
        "recorded response rendered",
    );
    assert!(screen.contains("course"));
    let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
    let path = store
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|session| session.message_count > 0)
        .unwrap()
        .path;
    assert_capture_session(&path, 1);
    let session = runtime::Session::load_from_path(&path).unwrap();
    let directory =
        runtime::Session::response_captures_dir_for(&path, &session.session_id).unwrap();
    assert_raw_capture_files(&directory, 1, &log);

    let mut resumed = env.spawn_with_env(&["--resume"], &variables);
    common::expect_input_line_cleared(&resumed, env.timeout(), "resumed capture prompt");
    let marker = common::turn_status_marker(&resumed);
    resumed.send("Continue the stream result\r").unwrap();
    common::expect_screen(
        &resumed,
        |_| {
            runtime::Session::load_from_path(&path).is_ok_and(|session| {
                session
                    .messages()
                    .iter()
                    .filter(|m| m.role == runtime::MessageRole::Assistant)
                    .count()
                    == 2
            })
        },
        env.timeout(),
        "resumed response persisted",
    );
    common::expect_turn_complete_after(
        &resumed,
        &marker,
        env.timeout(),
        "resumed response complete",
    );
    resumed.send("/exit\r").unwrap();
    assert_eq!(resumed.expect_eof().unwrap(), 0);
    assert_capture_session(&path, 2);
    assert_raw_capture_files(&directory, 2, &log);
    let bodies = provider.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let assistant = bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert!(assistant["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|block| block["type"] == "thinking" && block["signature"] == "diagnostic-signature"));
    assert!(assistant["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|block| block["type"] == "text" && block["text"] == CAPTURE_TEXT));
}

#[test]
fn raw_stream_capture_rearms_after_idle_batches() {
    let env = TestEnv::new_mock("raw-stream-idle-batches");
    let provider = StreamProvider::new(ResponseKind::CaptureIdleGaps);
    configure_peer(&env, &provider, ResponseKind::CaptureIdleGaps);
    let mut cli = env.spawn(&[]);
    common::expect_input_line_cleared(&cli, env.timeout(), "idle capture prompt");
    let marker = common::turn_status_marker(&cli);
    cli.send("Report the stream result\r").unwrap();
    let (_, directory) = capture_session_paths(&env);
    let mut previous = 0;
    for part in 0..2 {
        common::expect_screen(
            &cli,
            |_| {
                std::fs::read_dir(&directory).is_ok_and(|entries| {
                    entries.filter_map(Result::ok).any(|entry| {
                        entry.path().extension().is_some_and(|ext| ext == "gz")
                            && entry.metadata().is_ok_and(|meta| meta.len() > previous)
                    })
                })
            },
            env.timeout(),
            "response batch reached real gzip file",
        );
        let body = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
            .unwrap();
        previous = std::fs::metadata(body).unwrap().len();
        // The server withholds all further bytes beyond the 100 ms batch interval.
        thread::sleep(Duration::from_millis(150));
        provider.capture_release.store(part + 1, Ordering::SeqCst);
    }
    common::expect_turn_complete_after(&cli, &marker, env.timeout(), "rearmed response complete");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let body = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
        .unwrap();
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&body).unwrap())
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(
        decoded,
        padded_capture_body("CAPTURE_REARM_SENTINEL", 16).as_bytes()
    );
    let metadata: Value = serde_json::from_slice(
        &std::fs::read(body.with_extension("").with_extension("json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["gzip_complete"], true);
    assert_eq!(metadata["saved_all_observed_bytes"], true);
    assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
}

#[test]
fn idle_response_capture_retires_without_waiting_for_http_eof() {
    reclaim_active_capture(false);
}

#[test]
fn response_capture_drains_native_io_before_reclaiming_an_active_runtime() {
    reclaim_active_capture(true);
}

fn block_capture_append(
    body: &std::path::Path,
    provider: &StreamProvider,
    timeout: Duration,
) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(body)
        .unwrap();
    file.lock().unwrap();
    provider.capture_release.store(1, Ordering::SeqCst);
    // Native append opens this real file then waits in the OS lock syscall.
    // Linux exposes that pending syscall; other hosts retain the same file
    // lock and the existing capture batch settling interval.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = format!(":{} ", file.metadata().unwrap().ino());
        let deadline = Instant::now() + timeout;
        while !std::fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| line.contains("->") && line.contains(&inode))
        {
            assert!(
                Instant::now() < deadline,
                "the CLI never entered the blocked native append"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = timeout;
        thread::sleep(Duration::from_millis(150));
    }
    file
}

fn assert_capture_io_remains_admitted(transcript: &std::path::Path, body: &std::path::Path) {
    use runtime::fs_backend::{FsBackend, StdFsBackend};

    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        assert!(
            transcript.exists() && body.exists(),
            "reclamation ran before admitted native I/O drained"
        );
        assert!(
            StdFsBackend
                .try_lock(
                    &transcript
                        .with_extension("responses.lock")
                        .to_string_lossy(),
                    30_000
                )
                .unwrap()
                .is_none(),
            "the response admission lock closed while its real append was still blocked"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn reclaim_active_capture(block_io: bool) {
    let env = TestEnv::new_mock("response-capture-retirement");
    let provider = StreamProvider::new(ResponseKind::CaptureIdleGaps);
    configure_peer(&env, &provider, ResponseKind::CaptureIdleGaps);
    let root = std::fs::canonicalize(env.workspace_root()).unwrap();
    let store = root
        .join(".scode/sessions")
        .join(runtime::session_control::workspace_fingerprint(&root));
    let seed = runtime::Session::new().with_workspace_root(&root);
    let transcript = runtime::session_control::session_transcript_path(&store, &seed.session_id);
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    // Seed legacy bytes directly: only the actual CLI owns storage handles or
    // discovers deletion work in this journey.
    std::fs::write(&transcript, seed.to_json().unwrap().render()).unwrap();
    let directory =
        runtime::Session::response_captures_dir_for(&transcript, &seed.session_id).unwrap();
    std::fs::write(root.join("independent.txt"), "keep independent data").unwrap();
    let mut cli = env.spawn(&["--resume", &seed.session_id]);
    common::expect_input_line_cleared(&cli, env.timeout(), "response owner ready");
    cli.send("Report the stream result\r").unwrap();
    let body_path = || {
        std::fs::read_dir(&directory).ok().and_then(|entries| {
            entries
                .filter_map(Result::ok)
                .find(|entry| {
                    entry.path().extension().is_some_and(|ext| ext == "gz")
                        && entry.metadata().is_ok_and(|metadata| metadata.len() > 10)
                })
                .map(|entry| entry.path())
        })
    };
    common::expect_screen(
        &cli,
        |_| body_path().is_some(),
        env.timeout(),
        "the first real response batch reached storage",
    );
    let body = body_path().unwrap();
    let blocked_file = block_io.then(|| block_capture_append(&body, &provider, env.timeout()));
    let controller = runtime::Session::new().with_workspace_root(&root);
    let controller_path =
        runtime::session_control::session_transcript_path(&store, &controller.session_id);
    std::fs::create_dir_all(controller_path.parent().unwrap()).unwrap();
    std::fs::write(controller_path, controller.to_json().unwrap().render()).unwrap();
    let mut deleter = env.spawn(&["--resume", &controller.session_id]);
    common::expect_input_line_cleared(&deleter, env.timeout(), "capture deletion controller ready");
    deleter
        .send(&format!("/session delete {} --force\r", seed.session_id))
        .unwrap();
    deleter.expect("Session deleted").unwrap();
    if blocked_file.is_some() {
        assert_capture_io_remains_admitted(&transcript, &body);
    }
    drop(blocked_file);
    let deadline = Instant::now() + env.timeout();
    while transcript.exists() {
        assert!(
            Instant::now() < deadline,
            "an idle HTTP recorder pinned deleted Session storage"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!directory.exists());
    assert!(
        provider.capture_release.load(Ordering::SeqCst) < 2,
        "the HTTP response is still open"
    );
    provider.capture_release.store(2, Ordering::SeqCst);
    cli.expect("session_deleted").unwrap();
    common::expect_input_line_cleared(
        &cli,
        env.timeout(),
        "deleted turn returned to its live runtime",
    );
    assert!(
        !transcript.exists() && !directory.exists(),
        "late body/finalization recreated Session storage"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("independent.txt")).unwrap(),
        "keep independent data"
    );
    assert!(transcript.with_extension("completions.json").exists());
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    deleter.send("/exit\r").unwrap();
    assert_eq!(deleter.expect_eof().unwrap(), 0);
}

#[test]
fn raw_stream_capture_can_be_disabled_or_budget_limited() {
    for configuration in [json!({"enabled":false}), json!({"maxSessionBytes":1})] {
        let env = TestEnv::new("raw-stream-disabled");
        if env.is_live() {
            return;
        }
        let provider = StreamProvider::new(ResponseKind::SignedCapture);
        configure_peer(&env, &provider, ResponseKind::SignedCapture);
        set_response_recording(&env, configuration);
        let mut cli = env.spawn(&["--print", "Report the stream result"]);
        assert_eq!(cli.expect_eof().unwrap(), 0);
        common::expect_screen(
            &cli,
            |screen| screen.contains("STREAM_BODY_VERIFIED"),
            env.timeout(),
            "uncaptured response rendered",
        );
        let (path, directory) = capture_session_paths(&env);
        assert_capture_session(&path, 1);
        assert!(
            !directory.exists() || std::fs::read_dir(directory).unwrap().next().is_none(),
            "disabled or exhausted recording must save no body"
        );
    }
}

#[test]
fn raw_stream_capture_write_failure_preserves_turn() {
    let env = TestEnv::new("raw-stream-write-failure");
    if env.is_live() {
        return;
    }
    let provider = StreamProvider::new(ResponseKind::SignedCapture);
    configure_peer(&env, &provider, ResponseKind::SignedCapture);
    let mut cli = env.spawn(&[]);
    common::expect_input_line_cleared(&cli, env.timeout(), "capture failure prompt");
    let (_, blocked) = capture_session_paths(&env);
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(&blocked, "preserve-existing-file").unwrap();
    cli.send("Report the stream result\r").unwrap();
    common::expect_screen(
        &cli,
        |screen| screen.contains("STREAM_BODY_VERIFIED"),
        env.timeout(),
        "capture failure must preserve real response",
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "capture failure turn complete");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(
        std::fs::read_to_string(blocked).unwrap(),
        "preserve-existing-file"
    );
}

fn set_response_recording(env: &TestEnv, recording: Value) {
    let path = env.config_home().join("settings.json");
    let mut settings: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => panic!("read fixture settings: {error}"),
    };
    settings["responseRecording"] = recording;
    std::fs::write(path, settings.to_string()).unwrap();
}

#[test]
fn raw_stream_capture_reuses_compression_without_rewriting_earlier_responses() {
    let env = TestEnv::new_mock("response-compression-reuse");
    let provider = StreamProvider::new(ResponseKind::CaptureDistinct);
    configure_peer(&env, &provider, ResponseKind::CaptureDistinct);
    let mut cli = env.spawn(&[]);
    common::expect_input_line_cleared(&cli, env.timeout(), "compression reuse prompt");
    let mut retained = std::collections::BTreeMap::new();
    let mut expected = std::collections::BTreeSet::new();
    for index in 0..6 {
        let marker = common::turn_status_marker(&cli);
        cli.send(&format!("Capture a separate response {index}\r"))
            .unwrap();
        common::expect_turn_complete_after(
            &cli,
            &marker,
            env.timeout(),
            "distinct archived response completed",
        );
        let (session, directory) = capture_session_paths(&env);
        expected.insert(padded_capture_body(
            &format!("ARCHIVE_CAPTURE_{index:02}_"),
            (index + 1) * 17,
        ));
        common::expect_screen(
            &cli,
            |_| {
                let files: Vec<_> = std::fs::read_dir(&directory)
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                    .collect();
                files.len() == index + 1
                    && files.iter().all(|path| {
                        std::fs::read(path)
                            .ok()
                            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                            .is_some_and(|value| {
                                value["gzip_complete"] == true
                                    && value["saved_all_observed_bytes"] == true
                            })
                    })
            },
            env.timeout(),
            "all response files finalized",
        );
        let mut decoded = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "gz") {
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            if let Some(previous) = retained.get(&path) {
                assert_eq!(
                    &bytes, previous,
                    "reusing compression changed an earlier file"
                );
            }
            let mut text = String::new();
            flate2::read::GzDecoder::new(bytes.as_slice())
                .read_to_string(&mut text)
                .unwrap();
            decoded.insert(text);
            retained.insert(path, bytes);
        }
        assert_eq!(
            decoded, expected,
            "response bodies or CRC state crossed captures"
        );
        let restored = runtime::Session::load_from_path(&session).unwrap();
        assert_eq!(
            restored
                .messages()
                .iter()
                .filter(|message| message.role == runtime::MessageRole::Assistant)
                .count(),
            index + 1
        );
    }
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
    assert_eq!(provider.requests.load(Ordering::SeqCst), 6);
}

fn capture_session_paths(env: &TestEnv) -> (std::path::PathBuf, std::path::PathBuf) {
    let path = runtime::SessionStore::from_cwd(env.workspace_root())
        .unwrap()
        .list_sessions()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .path;
    let session = runtime::Session::load_from_path(&path).unwrap();
    let directory =
        runtime::Session::response_captures_dir_for(&path, &session.session_id).unwrap();
    (path, directory)
}

#[test]
fn raw_stream_capture_keeps_streaming_and_resume_responsive() {
    let mut cases = [
        ("response-log-perf-off", false, 0),
        ("response-log-perf-on", true, 0),
        ("response-log-perf-history", true, 1000),
    ];
    let order = std::env::var("SCODE_TEST_RESPONSE_LOG_PERF_ORDER")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    cases.rotate_left(order % 3);
    if order >= 3 {
        cases.reverse();
    }
    for (label, enabled, old_logs) in cases {
        let env = TestEnv::new_mock(label);
        let provider = StreamProvider::new(ResponseKind::CapturePaced);
        configure_peer(&env, &provider, ResponseKind::CapturePaced);
        set_response_recording(&env, json!({"enabled":enabled}));
        let seed = runtime::Session::new().with_workspace_root(env.workspace_root());
        let session_id = seed.session_id.clone();
        let path = runtime::SessionStore::from_cwd(env.workspace_root())
            .unwrap()
            .create_handle(&seed.session_id)
            .path;
        seed.save_to_path(&path).unwrap();
        let directory =
            runtime::Session::response_captures_dir_for(&path, &seed.session_id).unwrap();
        drop(seed);
        seed_old_response_logs(&directory, old_logs);
        let started = Instant::now();
        let mut cli = env.spawn(&["--resume", &session_id]);
        common::expect_input_line_cleared(&cli, env.timeout(), "resume performance prompt");
        let ready_ms = started.elapsed().as_secs_f64() * 1000.0;
        let sent = Instant::now();
        cli.send("Report the stream result\r").unwrap();
        common::expect_screen(
            &cli,
            |screen| screen.contains("STREAM_BODY_VERIFIED"),
            env.timeout(),
            "first streamed text",
        );
        let first_text_ms = sent.elapsed().as_secs_f64() * 1000.0;
        common::expect_screen(
            &cli,
            |_| {
                runtime::Session::load_from_path(&path).is_ok_and(|session| {
                    session
                        .messages()
                        .iter()
                        .any(|message| message.role == runtime::MessageRole::Assistant)
                })
            },
            env.timeout(),
            "paced response persisted",
        );
        common::expect_input_line_cleared(&cli, env.timeout(), "paced response prompt");
        let response_ms = sent.elapsed().as_secs_f64() * 1000.0;
        assert!(!common::screen_tail(&cli, 12000).contains("SSE_LOG_ONLY_PADDING"));
        let ending = Instant::now();
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
        let exit_ms = ending.elapsed().as_secs_f64() * 1000.0;
        let bodies: Vec<_> = std::fs::read_dir(&directory)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "gz")
                    && !path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("old-")
            })
            .collect();
        assert_eq!(bodies.len(), usize::from(enabled));
        if let Some(body) = bodies.first() {
            let mut raw = String::new();
            flate2::read::GzDecoder::new(std::fs::File::open(body).unwrap())
                .read_to_string(&mut raw)
                .unwrap();
            assert!(raw.contains("SSE_LOG_ONLY_PADDING"));
            assert!(raw.contains("event: message_stop"));
            let metadata: Value = serde_json::from_slice(
                &std::fs::read(body.with_extension("").with_extension("json")).unwrap(),
            )
            .unwrap();
            assert_eq!(metadata["saved_all_observed_bytes"], true);
        }
        println!(
            "RESPONSE_LOG_PERFORMANCE {}",
            json!({"case":label,"enabled":enabled,"old_logs":old_logs,"ready_ms":ready_ms,"first_text_ms":first_text_ms,"response_ms":response_ms,"exit_ms":exit_ms})
        );
    }
}

#[test]
fn raw_stream_capture_burst_preserves_output_and_reports_any_missing_evidence() {
    let env = TestEnv::new_mock("response-log-burst");
    let provider = StreamProvider::new(ResponseKind::CaptureBurst);
    configure_peer(&env, &provider, ResponseKind::CaptureBurst);
    let mut cli = env.spawn(&["--print", "Report the stream result"]);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    common::expect_screen(
        &cli,
        |screen| screen.contains("STREAM_BODY_VERIFIED"),
        env.timeout(),
        "burst response rendered",
    );
    let (path, directory) = capture_session_paths(&env);
    let session = runtime::Session::load_from_path(&path).unwrap();
    assert!(session.messages().iter().flat_map(|m| &m.blocks).any(|block|
        matches!(block, runtime::ContentBlock::Text { text } if text == "STREAM_BODY_VERIFIED")));
    let body = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
        .unwrap();
    let mut saved = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&body).unwrap())
        .read_to_end(&mut saved)
        .unwrap();
    let metadata: Value = serde_json::from_slice(
        &std::fs::read(body.with_extension("").with_extension("json")).unwrap(),
    )
    .unwrap();
    let expected = padded_capture_body("SSE_BURST_CAPTURE_PADDING", 8192);
    assert_eq!(
        saved,
        &expected.as_bytes()[..saved.len()],
        "background batches preserve a contiguous wire prefix"
    );
    assert_eq!(metadata["gzip_complete"], true);
    assert_eq!(metadata["observed_bytes"], expected.len());
    assert_eq!(metadata["saved_bytes"], saved.len());
    if saved.len() == expected.len() {
        assert_eq!(metadata["saved_all_observed_bytes"], true);
        assert!(metadata["capture_error"].is_null());
    } else {
        assert_eq!(metadata["saved_all_observed_bytes"], false);
        assert_eq!(metadata["truncated"], true);
        assert_eq!(
            metadata["capture_error"],
            "response_capture_queue_saturated"
        );
    }
}

#[test]
fn raw_stream_capture_truncation_preserves_complete_assistant() {
    let env = TestEnv::new("raw-stream-truncated");
    if env.is_live() {
        return;
    }
    let provider = StreamProvider::new(ResponseKind::SignedCapture);
    configure_peer(&env, &provider, ResponseKind::SignedCapture);
    set_response_recording(&env, json!({"maxResponseBytes":80}));
    let mut cli = env.spawn(&["--print", "Report the stream result"]);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    let (path, directory) = capture_session_paths(&env);
    assert_capture_session(&path, 1);
    let body = std::fs::read_dir(directory)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
        .unwrap();
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&body).unwrap())
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, &signed_capture_body().as_bytes()[..80]);
    let metadata: Value = serde_json::from_slice(
        &std::fs::read(body.with_extension("").with_extension("json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["saved_all_observed_bytes"], false);
    assert_eq!(metadata["gzip_complete"], true);
    assert_eq!(metadata["saved_bytes"], 80);
}

fn refusal_body(kind: ResponseKind) -> Option<String> {
    if !kind.is_refused() {
        return None;
    }
    let details = json!({"type":"refusal","category":"cyber","explanation":"The provider declined this request."});
    if matches!(kind, ResponseKind::RefusedJson) {
        return Some(json!({"type":"message","id":"refused-json","role":"assistant","model":"sonnet","content":[],"stop_reason":"refusal","stop_details":details,"usage":{"input_tokens":12,"output_tokens":0}}).to_string());
    }
    let mut body = response_body(false, !matches!(kind, ResponseKind::RefusedAfterText));
    let event = json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":details},"usage":{"input_tokens":12,"output_tokens":0}});
    write!(&mut body, "event: message_delta\ndata: {event}").unwrap();
    if !matches!(kind, ResponseKind::RefusedTail) {
        body.push_str("\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
    }
    Some(body)
}

#[test]
fn raw_stream_capture_records_each_streaming_protocol() {
    for (kind, marker) in [
        (ResponseKind::ChatDoneKeepAlive, "data: [DONE]"),
        (
            ResponseKind::ResponsesDoneKeepAlive,
            "event: response.completed",
        ),
        (ResponseKind::GeminiCapture, "\"candidates\""),
    ] {
        let env = TestEnv::new("raw-stream-protocols");
        if env.is_live() {
            return;
        }
        let provider = StreamProvider::new(kind);
        configure_peer(&env, &provider, kind);
        let mut cli = env.spawn(&["--print", "Report the stream result"]);
        assert_eq!(cli.expect_eof().unwrap(), 0);
        common::expect_screen(
            &cli,
            |screen| screen.contains("STREAM_BODY_VERIFIED"),
            env.timeout(),
            "actual adapter response",
        );
        let (_, directory) = capture_session_paths(&env);
        let body = std::fs::read_dir(directory)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "gz"))
            .unwrap();
        let mut raw = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&body).unwrap())
            .read_to_string(&mut raw)
            .unwrap();
        assert!(
            raw.contains(marker),
            "save the real protocol before normalization: {raw}"
        );
        assert!(raw.contains("STREAM_BODY_VERIFIED"));
        let metadata: Value = serde_json::from_slice(
            &std::fs::read(body.with_extension("").with_extension("json")).unwrap(),
        )
        .unwrap();
        assert_eq!(metadata["gzip_complete"], true);
        assert_eq!(metadata["saved_all_observed_bytes"], true);
    }
}

fn configure_peer(env: &TestEnv, provider: &StreamProvider, kind: ResponseKind) {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["auth_modes"]["api-key"]["anthropic"]["baseUrl"] = json!(provider.url);
    if matches!(kind, ResponseKind::GeminiCapture) {
        config["auth_modes"]["api-key"]["gemini"] =
            json!({"baseUrl":provider.url,"apiKey":"test-pty-key"});
        config["models"]["sonnet"] = json!({"alias":"sonnet","providers":{"api-key":{"provider":"gemini","model":"gemini-2.5-flash"}}});
    }
    if let Some(format) = kind.api_format() {
        config["models"]["sonnet"] = json!({"alias":"sonnet", "providers":{"api-key":{
            "provider":"anthropic", "model":"sonnet", "api":format
        }}});
    }
    std::fs::write(path, config.to_string()).unwrap();
}

#[test]
fn openai_session_header_survives_resume() {
    for kind in [
        ResponseKind::ChatDoneKeepAlive,
        ResponseKind::ResponsesDoneKeepAlive,
    ] {
        let env = TestEnv::new_mock("openai-gateway-session");
        let provider = StreamProvider::new(kind);
        configure_peer(&env, &provider, kind);
        let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
        let turn = |resume: Option<&str>| {
            let mut args = vec!["--print", "Report the stream result"];
            if let Some(id) = resume {
                args.extend(["--resume", id]);
            }
            let mut cli = env.spawn(&args);
            assert_eq!(cli.expect_eof().unwrap(), 0);
            common::expect_screen(
                &cli,
                |screen| screen.contains("STREAM_BODY_VERIFIED"),
                env.timeout(),
                "completed gateway request",
            );
        };
        turn(None);
        let first = store.latest_session().unwrap().id;
        turn(None);
        let second = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.id != first)
            .expect("a second conversation")
            .id;
        turn(Some(&first));

        let ids = provider.routing_headers.lock().unwrap();
        assert_eq!(ids.len(), 3);
        let mut request_ids = std::collections::HashSet::new();
        for (request, expected) in ids.iter().zip([&first, &second, &first]) {
            assert_eq!(request.session_ids, std::slice::from_ref(expected));
            assert_eq!(request.request_ids.len(), 1);
            assert_ne!(request.request_ids[0], "");
            assert_ne!(&request.request_ids[0], expected);
            assert!(request_ids.insert(&request.request_ids[0]));
        }
    }
}

#[test]
fn spliced_attempts_preserve_partial_progress_without_mixing_cache_usage() {
    check_response(ResponseKind::SplicedAttempts);
}

#[test]
fn history_migration_is_visible_and_stays_out_of_the_transcript() {
    check_response(ResponseKind::HistoryMigration);
}

#[test]
fn successful_start_with_zero_cache_creation_reaches_session_accounting() {
    check_response(ResponseKind::RetryUsageComplete);
}

// render takes a closure over screens with different lifetimes.
#[allow(clippy::redundant_closure_for_method_calls)]
fn check_response(kind: ResponseKind) {
    let env = TestEnv::new("stream-body-close");
    if env.is_live() {
        return;
    } // the peer must produce the specified protocol fault
    let provider = StreamProvider::new(kind);
    configure_peer(&env, &provider, kind);
    let log_path = env.workspace_root().join("provider-events.jsonl");
    let mut args = vec!["--permission-mode", "read-only"];
    if !matches!(
        kind,
        ResponseKind::OverloadedThenComplete | ResponseKind::HistoryMigration
    ) {
        args.push("--print");
    }
    args.push("Report the stream result");
    if matches!(
        kind,
        ResponseKind::ChatTotalOnly | ResponseKind::UsageAtStart
    ) {
        args.extend(["--output-format", "json"]);
    }
    let mut cli = env.spawn_with_env(
        &args,
        &[
            ("SCODE_LOG_BODIES", "1"),
            ("SCODE_LOG_PATH", log_path.to_str().unwrap()),
            ("SUDOCODE_API_READ_TIMEOUT", "2"),
        ],
    );
    cli.set_default_timeout(common::at_least(Duration::from_secs(45)));
    let is_missing_model = matches!(
        kind,
        ResponseKind::MissingModelUnavailable
            | ResponseKind::MissingModelCodeUnavailable
            | ResponseKind::MissingModelCodeOnlyUnavailable
    );
    if is_missing_model {
        cli.set_default_timeout(common::at_least(Duration::from_secs(15)));
    }
    if matches!(kind, ResponseKind::HistoryMigration) {
        for status in [
            r"Restoring conversation history \(0/800 turns\)",
            r"Restoring conversation history \(400/800 turns\)",
            r"Conversation history restored \(800/800 turns\)",
        ] {
            cli.expect(status)
                .expect("history restore progress is visible in the original conversation");
        }
    }
    if matches!(kind, ResponseKind::OverloadedThenComplete) {
        cli.expect(r"retry 1/8 .* 503")
            .expect("a transient 503 must report its retry");
    }
    let exit = cli.expect_eof().unwrap_or_else(|error| {
        panic!(
            "stream did not complete: {error}; requests={}\n{}",
            provider.requests.load(Ordering::SeqCst),
            common::screen_tail(&cli, 12000)
        )
    });
    if matches!(
        kind,
        ResponseKind::AlwaysEmpty | ResponseKind::AlwaysEmptyThinking
    ) {
        assert_ne!(exit, 0, "two empty responses cannot complete a turn");
    }
    // expect_eof waits for the child, not the PTY reader. ConPTY can deliver
    // the final diagnostic after the process has already exited.
    let screen = common::expect_screen(
        &cli,
        |screen| {
            if exit == 0 {
                screen.contains(
                    if matches!(
                        kind,
                        ResponseKind::SplicedAttempts | ResponseKind::RetryUsageComplete
                    ) {
                        "RETRY_USAGE_SUCCESS"
                    } else {
                        "STREAM_BODY_VERIFIED"
                    },
                )
            } else {
                common::screen_contains(screen, "runtime_error:")
            }
        },
        env.timeout(),
        "complete process output",
    );
    ResponseCheck {
        kind,
        env: &env,
        provider: &provider,
        screen: &screen,
        exit,
        log_path: &log_path,
    }
    .assert_result();
}

fn assert_progress_trace(log_path: &std::path::Path) {
    let events: Vec<Value> = std::fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let request_id = events
        .iter()
        .find(|event| event["event"] == "request_debug")
        .unwrap()["attributes"]["request_id"]
        .as_str()
        .unwrap();
    let rows: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "response_stream_progress")
        .map(|event| &event["attributes"])
        .collect();
    assert!(
        rows.len() >= 3,
        "headers, bytes and completion must be observable"
    );
    assert_eq!(rows[0]["bytes_read"], 0);
    assert_eq!(rows[0]["finished"], false);
    let last = rows.last().unwrap();
    assert_eq!(last["finished"], true);
    assert!(last["bytes_read"].as_u64().unwrap() > 0);
    assert!(last["normalized_events"].as_u64().unwrap() > 0);
    for row in rows {
        assert_eq!(
            row["request_id"], request_id,
            "transport, progress and usage share the client ID"
        );
        assert!(row.get("body").is_none() && row.get("content").is_none());
        assert!(
            !row.to_string().contains("STREAM_BODY_VERIFIED"),
            "progress is metadata only"
        );
    }
    assert!(events.iter().any(|event| event["event"] == "response_usage"
        && event["attributes"]["request_id"] == request_id));
}

fn assert_refusal_screen(screen: &str) {
    let squeezed: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(squeezed.contains("providerrefusedtherequest"), "{screen}");
    assert!(squeezed.contains("cyber"), "{screen}");
    assert!(
        squeezed.contains("Theproviderdeclinedthisrequest."),
        "{screen}"
    );
    assert!(
        !screen.contains("assistant stream produced no content"),
        "{screen}"
    );
    assert!(
        squeezed.contains("[error-kind:provider_refusal]"),
        "{screen}"
    );
}

fn assert_refusal_trace(log_path: &std::path::Path) {
    let events: Vec<Value> = std::fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let refusals: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "provider_refusal")
        .collect();
    assert_eq!(refusals.len(), 1, "the report needs one structured refusal");
    assert_eq!(refusals[0]["attributes"]["category"], "cyber");
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "response_usage"
                && event["attributes"]["input_tokens"] == 12),
        "refusal usage must still be recorded"
    );
}

#[test]
fn disabling_streaming_requests_a_complete_message_in_the_cli() {
    let env = TestEnv::new("buffered-message-mode");
    if env.is_live() {
        return;
    }
    let kind = ResponseKind::BufferedComplete;
    let provider = StreamProvider::new(kind);
    configure_peer(&env, &provider, kind);
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["streaming"] = json!(false);
    std::fs::write(path, config.to_string()).unwrap();

    let mut cli = env.spawn_with_env(&["--print", "Report the response"], &[]);
    assert_eq!(cli.expect_eof().unwrap(), 0);
    common::expect_screen(
        &cli,
        |screen| common::screen_contains(screen, "Buffered response verified."),
        env.timeout(),
        "completed buffered response",
    );
    let bodies = provider.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    // Messages defaults to a complete response when the stream field is omitted.
    if let Some(stream) = bodies[0].get("stream") {
        assert_eq!(stream, &Value::Bool(false));
    }
}

#[test]
fn terminal_response_survives_a_broken_http_body() {
    check_response(ResponseKind::Complete);
}

#[test]
fn logical_stop_completes_without_a_coalesced_message_stop() {
    check_response(ResponseKind::StopReasonOnly);
}

#[test]
fn logical_stop_drains_a_delayed_terminal_event_before_releasing_the_response() {
    check_response(ResponseKind::DelayedTerminal);
}

#[test]
fn logical_stop_with_a_nonterminating_body_has_bounded_recovery() {
    check_response(ResponseKind::StopReasonKeepAlive);
}

#[test]
fn interrupted_content_is_not_a_successful_response() {
    check_response(ResponseKind::Interrupted);
}

#[test]
fn empty_terminal_response_retries_and_returns_the_answer() {
    check_response(ResponseKind::EmptyThenComplete);
}

#[test]
fn repeated_empty_terminal_responses_fail_after_one_retry() {
    check_response(ResponseKind::AlwaysEmpty);
}

#[test]
fn unsigned_empty_thinking_recovers_once_and_returns_the_answer() {
    check_response(ResponseKind::EmptyThinkingThenComplete);
}

#[test]
fn unsigned_empty_thinking_cannot_complete_a_turn_after_recovery() {
    check_response(ResponseKind::AlwaysEmptyThinking);
}

#[test]
fn invalid_request_status_digits_do_not_make_a_live_test_skip() {
    check_response(ResponseKind::InvalidRequestWithStatusDigits);
}

#[test]
fn missing_model_http_status_is_recognized_as_unavailable() {
    check_response(ResponseKind::MissingModel);
}

#[test]
fn explicit_stream_refusal_is_reported_without_retry() {
    check_response(ResponseKind::RefusedStream);
}

#[test]
fn explicit_json_refusal_is_reported_without_retry() {
    check_response(ResponseKind::RefusedJson);
}

#[test]
fn explicit_refusal_after_partial_text_cannot_succeed() {
    check_response(ResponseKind::RefusedAfterText);
}

#[test]
fn explicit_refusal_in_unterminated_tail_is_not_retried_as_truncation() {
    check_response(ResponseKind::RefusedTail);
}

#[test]
fn initial_usage_survives_a_zero_filled_terminal_snapshot() {
    check_response(ResponseKind::UsageAtStart);
}

#[test]
fn chat_done_finishes_without_http_eof_and_preserves_usage() {
    check_response(ResponseKind::ChatDoneKeepAlive);
}

#[test]
fn responses_completed_finishes_without_http_eof_and_preserves_usage() {
    check_response(ResponseKind::ResponsesDoneKeepAlive);
}

#[test]
fn reported_total_survives_print_persistence_and_resume_without_inventing_a_breakdown() {
    check_response(ResponseKind::ChatTotalOnly);
}

#[test]
fn typed_missing_model_503_fails_once_with_the_provider_reason() {
    check_response(ResponseKind::MissingModelUnavailable);
}

#[test]
fn openai_missing_model_code_503_fails_once_with_the_provider_reason() {
    check_response(ResponseKind::MissingModelCodeUnavailable);
}

#[test]
fn code_only_missing_model_503_fails_once_with_the_provider_reason() {
    check_response(ResponseKind::MissingModelCodeOnlyUnavailable);
}

#[test]
fn ordinary_503_retries_visibly_and_completes() {
    check_response(ResponseKind::OverloadedThenComplete);
}

#[test]
fn anthropic_no_retry_header_reports_rate_limit_without_resending() {
    let env = TestEnv::new("provider-no-retry");
    if env.is_live() {
        return;
    }
    let kind = ResponseKind::RateLimitedWithoutRetry;
    let provider = StreamProvider::new(kind);
    configure_peer(&env, &provider, kind);
    let mut cli = env.spawn(&[
        "--print",
        "--permission-mode",
        "read-only",
        "Report the stream result",
    ]);
    assert_ne!(
        cli.expect_eof().unwrap(),
        0,
        "a rate-limited request must fail"
    );
    assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
    common::expect_screen(
        &cli,
        |screen| common::screen_contains(screen, "Capacity unavailable for this request"),
        env.timeout(),
        "rate-limit response reaches the CLI",
    );
}

#[test]
fn anthropic_terminal_rate_limit_replays_same_request_after_heartbeats() {
    check_terminal_rate_limit(StreamRateLimit::AfterHeartbeats, 2, true);
}

#[test]
fn anthropic_terminal_rate_limit_replays_same_request_after_history_restore() {
    check_terminal_rate_limit(StreamRateLimit::AfterHistoryRestore, 2, true);
}

#[test]
fn anthropic_terminal_rate_limit_preserves_usage_before_output() {
    check_terminal_rate_limit(StreamRateLimit::AfterMessageStart, 2, true);
}

#[test]
fn anthropic_terminal_rate_limit_honors_retry_after() {
    check_terminal_rate_limit(StreamRateLimit::WithRetryAfter, 2, true);
}

#[test]
fn anthropic_terminal_rate_limit_honors_retry_veto() {
    check_terminal_rate_limit(StreamRateLimit::WithoutRetry, 1, false);
}

#[test]
fn anthropic_terminal_rate_limit_honors_streamed_retry_guidance() {
    check_terminal_rate_limit(StreamRateLimit::WithFrameDelay, 2, true);
    check_terminal_rate_limit(StreamRateLimit::WithFrameVeto, 1, false);
}

#[test]
fn anthropic_terminal_rate_limit_surfaces_billing_quota_without_resending() {
    check_terminal_rate_limit(StreamRateLimit::BillingQuota, 1, false);
}

#[test]
fn anthropic_terminal_rate_limit_keeps_output_in_the_same_http_chunk() {
    check_terminal_rate_limit(StreamRateLimit::AfterOutput, 2, true);
}

#[test]
fn anthropic_terminal_rate_limit_replay_is_bounded() {
    check_terminal_rate_limit(StreamRateLimit::Repeated, 2, false);
}

fn check_terminal_rate_limit(case: StreamRateLimit, attempts: usize, completes: bool) {
    let env = TestEnv::new("stream-rate-limit");
    if env.is_live() {
        return;
    }
    let kind = ResponseKind::StreamRateLimit(case);
    let provider = StreamProvider::new(kind);
    configure_peer(&env, &provider, kind);
    let log_path = env.workspace_root().join("rate-limit-events.jsonl");
    let mut args = vec![
        "--print",
        "--permission-mode",
        "read-only",
        "Finish the original turn",
    ];
    if matches!(case, StreamRateLimit::AfterMessageStart) {
        args.extend(["--output-format", "json"]);
    }
    let mut cli = env.spawn_with_env(&args, &[("SCODE_LOG_PATH", log_path.to_str().unwrap())]);
    let exit = cli.expect_eof().unwrap();
    let continues = matches!(case, StreamRateLimit::AfterOutput);
    let expected = if continues {
        "CONTINUED_AFTER_RATE_LIMIT"
    } else if completes {
        "STREAM_BODY_VERIFIED"
    } else {
        "Capacity unavailable for this stream"
    };
    common::expect_screen(
        &cli,
        |screen| common::screen_contains(screen, expected),
        env.timeout(),
        "stream completed or surfaced its terminal error",
    );
    assert_eq!(exit == 0, completes);
    let requests = provider.bodies.lock().unwrap();
    assert_eq!(requests.len(), attempts, "{case:?}");
    if continues {
        let recovered = requests[1]["messages"].as_array().unwrap();
        assert!(
            recovered.iter().any(|message| {
                message["role"] == "assistant"
                    && message["content"]
                        .to_string()
                        .contains("STREAM_BODY_VERIFIED")
            }),
            "the continuation includes already decoded output"
        );
    } else if attempts == 2 {
        assert_eq!(requests[0], requests[1], "replay the same turn and session");
    }
    if matches!(case, StreamRateLimit::AfterHistoryRestore) {
        let attempts: Vec<_> = anthropic_message_request_starts(&log_path)
            .map(|row| row["attributes"]["attempt"].as_u64().unwrap())
            .collect();
        assert_eq!(attempts, [1, 2], "retry inside the original request budget");
    }
    if matches!(case, StreamRateLimit::AfterMessageStart) {
        common::expect_screen(
            &cli,
            |screen| common::screen_contains(screen, "\"input_tokens\":24"),
            env.timeout(),
            "the CLI counts both reported input usages",
        );
        let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
        let info = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.message_count > 0)
            .expect("the CLI saved the turn");
        let session = runtime::Session::load_from_path(&info.path).unwrap();
        assert_eq!(session.messages().len(), 2, "one prompt and one real reply");
        let usage = runtime::UsageTracker::from_session(&session).cumulative_usage();
        assert_eq!(usage.input_tokens, 24, "reloading preserves both receipts");
        assert_eq!(usage.output_tokens, 8);
    }
    if matches!(
        case,
        StreamRateLimit::WithRetryAfter
            | StreamRateLimit::WithFrameDelay
            | StreamRateLimit::AfterOutput
    ) {
        let starts: Vec<_> = anthropic_message_request_starts(&log_path)
            .map(|row| row["attributes"]["timestamp_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(starts.len(), 2);
        assert!(
            starts[1] >= starts[0] + 2_000,
            "server asked for a two-second delay"
        );
    }
}

fn anthropic_message_request_starts(log_path: &Path) -> impl Iterator<Item = Value> {
    BufReader::new(std::fs::File::open(log_path).unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .filter(|row| {
            row["event"] == "request_started" && row["attributes"]["path"] == "/v1/messages"
        })
}

fn liveness_response(
    socket: &mut TcpStream,
    kind: ResponseKind,
    index: usize,
    stop: &AtomicBool,
    disconnect: Option<&BodyDisconnect>,
) -> bool {
    if !kind.is_liveness_fixture() {
        return false;
    }
    if matches!(kind, ResponseKind::ToolThenEmptyThenComplete) && index > 0 {
        // The normal response fixture sends one terminal empty response and
        // then a final answer, after the first request's real tool execution.
        return false;
    }
    if write_retry_fixture(socket, kind, index) {
        return true;
    }
    let tool_turn = matches!(
        kind,
        ResponseKind::ToolThenHeartbeat
            | ResponseKind::ToolThenSlowStart
            | ResponseKind::ToolThenEmptyThenComplete
    ) && index == 0;
    // These drop mid-response on the first request only; later requests are
    // the continuation and complete with different text.
    let drops_once = kind.drops_once();
    let tool_then_drop = matches!(kind, ResponseKind::ToolThenDrop) && index == 0;
    let terminal_error = kind.terminal_stream_error(index);
    let partial = matches!(
        kind,
        ResponseKind::NativePartial | ResponseKind::ChatPartial | ResponseKind::ResponsesPartial
    ) || (drops_once && index == 0 && terminal_error.is_none());
    let texts = if drops_once && index > 0 {
        ["CONTINUED_", "AFTER_", "DROP"]
    } else if disconnect.is_some() && index == 0 {
        // A paragraph boundary makes admission observable while the stream stays open.
        ["STREAM_", "BODY_", "VERIFIED\n\n"]
    } else {
        ["STREAM_", "BODY_", "VERIFIED"]
    };
    let slow = matches!(
        kind,
        ResponseKind::NativeSlow
            | ResponseKind::NativeDeferredOutput
            | ResponseKind::ChatSlow
            | ResponseKind::ResponsesSlow
    );
    let heartbeat = matches!(
        kind,
        ResponseKind::AlwaysHeartbeat | ResponseKind::FiniteHeartbeat
    ) || (matches!(
        kind,
        ResponseKind::HeartbeatAfterOverload | ResponseKind::ToolThenHeartbeat
    ) && index == 1)
        || (matches!(
            kind,
            ResponseKind::NativeHeartbeat
                | ResponseKind::ChatHeartbeat
                | ResponseKind::ChatAnnotations
                | ResponseKind::ResponsesHeartbeat
        ) && index == 0);
    let (prefix, mut deltas, mut tail) = liveness_frames(kind, texts, tool_turn, tool_then_drop);
    if let Some(error) = terminal_error {
        tail = error;
    }
    if matches!(kind, ResponseKind::NativeDeferredOutput) {
        let notices = (1..=4).map(|sequence| {
            format!(
                "event: ping\ndata: {}\n\n",
                json!({"type": "ping", "sudoapi_sdk_progress": sequence})
            )
        });
        deltas.splice(..0, notices);
    }
    let body = format!("{prefix}{}{tail}", deltas.join(""));
    let length = if heartbeat || partial {
        1_000_000
    } else {
        body.len()
    };
    if write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").is_err() { return true; }
    if matches!(kind, ResponseKind::ToolThenSlowStart) && index == 1 {
        thread::sleep(Duration::from_secs(12));
    }
    if !heartbeat {
        let _ = socket.write_all(prefix.as_bytes());
        for delta in &deltas {
            if slow {
                thread::sleep(Duration::from_millis(900));
            }
            if socket.write_all(delta.as_bytes()).is_err() {
                return true;
            }
        }
        if !partial {
            let _ = socket.write_all(tail.as_bytes());
        }
    }
    if heartbeat || partial {
        hold_stream_open(socket, kind, &body, stop, disconnect);
    }
    true
}

fn write_retry_fixture(socket: &mut TcpStream, kind: ResponseKind, index: usize) -> bool {
    let (headers, body) = match (kind, index) {
        (
            ResponseKind::HeartbeatAfterOverload | ResponseKind::NativeHeartbeatEofAfterOverload,
            0,
        ) => (
            "503 Service Unavailable",
            r#"{"error":{"type":"overloaded_error","message":"temporarily overloaded"}}"#,
        ),
        (ResponseKind::NativeHeartbeatEofAfterOverload, 1) => (
            "200 OK\r\nContent-Type: text/event-stream",
            ": heartbeat\n\n",
        ),
        // No signature, answer text, tool call or message_stop has arrived.
        (ResponseKind::NativeThinkingDrop | ResponseKind::NativeThinkingEof, 0) => (
            "200 OK\r\nContent-Type: text/event-stream",
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"live\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"sonnet\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Unfinished reasoning\"}}\n\n",
            ),
        ),
        _ => return false,
    };
    let length = if matches!(kind, ResponseKind::NativeThinkingDrop) {
        body.len() + 1 // Truncate HTTP as well as the model stream.
    } else {
        body.len()
    };
    let _ = write!(
        socket,
        "HTTP/1.1 {headers}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
    );
    true
}

fn hold_stream_open(
    socket: &mut TcpStream,
    kind: ResponseKind,
    body: &str,
    stop: &AtomicBool,
    disconnect: Option<&BodyDisconnect>,
) {
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let started = std::time::Instant::now();
    while !stop.load(Ordering::SeqCst) && !peer_closed(socket) {
        if let Some(disconnect) =
            disconnect.filter(|disconnect| disconnect.ready.load(Ordering::SeqCst))
        {
            if matches!(disconnect.failure, BodyFailure::Reset) {
                socket2::SockRef::from(&*socket)
                    .set_linger(Some(Duration::ZERO))
                    .unwrap();
            }
            disconnect.fired.store(true, Ordering::SeqCst);
            break;
        }
        if matches!(kind, ResponseKind::FiniteHeartbeat)
            && started.elapsed() >= Duration::from_secs(3)
        {
            let _ = socket.write_all(body.as_bytes());
            break;
        }
        if matches!(kind, ResponseKind::NativeHeartbeat) {
            // Progress is only meaningful after this HTTP attempt has accepted a message.
            let notice =
                json!({"type":"ping", "sudoapi_sdk_progress": started.elapsed().as_millis() + 1});
            if write!(socket, "event: ping\ndata: {notice}\n\n").is_err() {
                break;
            }
        }
        let frame: &[u8] = if matches!(kind, ResponseKind::NativePartial) {
            // A repeated notice cannot keep a stalled, already accepted turn alive.
            b"event: ping\ndata: {\"type\":\"ping\",\"sudoapi_sdk_progress\":1}\n\n"
        } else if matches!(kind, ResponseKind::ChatAnnotations) {
            b"data: {\"id\":\"\",\"model\":\"\",\"choices\":[{\"index\":0,\"finish_reason\":null,\"content_filter_results\":{}}]}\n\n"
        } else {
            b": ping\n\n"
        };
        if socket.write_all(frame).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn check_liveness(
    kind: ResponseKind,
    read_timeout: &str,
    expected_requests: usize,
    is_success: bool,
) {
    let env = TestEnv::new_mock("stream-liveness");
    let provider = StreamProvider::new(kind);
    check_liveness_with_provider(
        kind,
        read_timeout,
        expected_requests,
        is_success,
        &env,
        &provider,
    );
}

fn check_liveness_with_provider(
    kind: ResponseKind,
    read_timeout: &str,
    expected_requests: usize,
    is_success: bool,
    env: &TestEnv,
    provider: &StreamProvider,
) {
    configure_peer(env, provider, kind);
    let log = env.workspace_root().join("stream-events.jsonl");
    let is_tool = matches!(
        kind,
        ResponseKind::ToolThenHeartbeat
            | ResponseKind::ToolThenSlowStart
            | ResponseKind::ToolThenEmptyThenComplete
            | ResponseKind::ToolThenDrop
    );
    let always_drops = matches!(
        kind,
        ResponseKind::NativePartial | ResponseKind::ChatPartial | ResponseKind::ResponsesPartial
    );
    let continues = always_drops || kind.drops_once();
    let interactive = (continues && !is_tool)
        || matches!(
            kind,
            ResponseKind::NativeHeartbeat
                | ResponseKind::NativeThinkingDrop
                | ResponseKind::NativeThinkingEof
                | ResponseKind::ChatHeartbeat
                | ResponseKind::ChatAnnotations
                | ResponseKind::ResponsesHeartbeat
                | ResponseKind::HeartbeatAfterOverload
                | ResponseKind::NativeHeartbeatEofAfterOverload
        );
    let mut args = vec![
        "--permission-mode",
        if is_tool {
            "danger-full-access"
        } else {
            "read-only"
        },
    ];
    if !interactive {
        args.push("--print");
    }
    args.push("Report the stream result");
    let mut cli = env.spawn_with_env(
        &args,
        &[
            ("SUDOCODE_API_READ_TIMEOUT", read_timeout),
            ("SCODE_LOG_BODIES", "1"),
            ("SCODE_LOG_PATH", log.to_str().unwrap()),
        ],
    );
    cli.set_default_timeout(common::at_least(Duration::from_secs(30)));
    release_body_disconnect(&mut cli, env, provider, is_tool);
    let code = cli.expect_eof().unwrap_or_else(|error| {
        panic!(
            "stream liveness: {error}; requests={}\n{}",
            provider.requests.load(Ordering::SeqCst),
            common::screen_tail(&cli, 6000)
        )
    });
    if let Some(disconnect) = &provider.disconnect {
        assert!(
            disconnect.fired.load(Ordering::SeqCst),
            "the real socket must disconnect"
        );
    }
    assert_eq!(code == 0, is_success, "{}", common::screen_tail(&cli, 6000));
    let actual_requests = provider.requests.load(Ordering::SeqCst);
    let diagnostic = if actual_requests == expected_requests {
        String::new()
    } else {
        liveness_diagnostic(kind, &cli, &log)
    };
    assert_eq!(actual_requests, expected_requests, "{diagnostic}");
    let screen = common::expect_screen(
        &cli,
        |s| {
            common::screen_contains(
                s,
                if kind.drops_once() {
                    "CONTINUED_AFTER_DROP"
                } else if is_success {
                    "STREAM_BODY_VERIFIED"
                } else if interactive {
                    "automatic replay disabled"
                } else {
                    "runtime_error:"
                },
            )
        },
        common::DEFAULT_TIMEOUT,
        "complete liveness result",
    );
    let observed = ResponseCheck {
        kind,
        env,
        provider,
        screen: &screen,
        exit: code,
        log_path: &log,
    };
    let bodies = provider.bodies.lock().unwrap();
    observed.assert_liveness_replay(&bodies, expected_requests, is_tool, continues);
    observed.assert_liveness_completion(&bodies, is_tool, always_drops, interactive);
}

/// Disconnect after visible output, or durable tool completion in print mode.
fn release_body_disconnect(
    cli: &mut pty_expect::PtySession,
    env: &TestEnv,
    provider: &StreamProvider,
    is_tool: bool,
) {
    let Some(disconnect) = &provider.disconnect else {
        return;
    };
    let budget = Duration::from_secs(30);
    let deadline = Instant::now() + common::at_least(budget);
    common::expect_screen(
        cli,
        |screen| {
            if is_tool {
                // Print mode publishes its final answer only. The saved tool
                // result proves admission before the deliberately lost body.
                has_completed_liveness_tool(env)
            } else {
                common::screen_contains(screen, "STREAM_BODY_VERIFIED")
            }
        },
        budget,
        "real response admitted before connection disconnect",
    );
    disconnect.ready.store(true, Ordering::SeqCst);
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .expect("disconnect admission fits the original receive budget");
    assert!(!remaining.is_zero());
    cli.set_default_timeout(remaining);
}

fn has_completed_liveness_tool(env: &TestEnv) -> bool {
    std::fs::read_to_string(env.workspace_root().join("once.txt"))
        .is_ok_and(|content| content == "once\n")
        && runtime::SessionStore::from_cwd(env.workspace_root())
            .ok()
            .and_then(|store| store.load_session("latest").ok())
            .is_some_and(|saved| {
                saved
                    .session
                    .messages()
                    .iter()
                    .flat_map(|message| &message.blocks)
                    .any(|block| {
                        matches!(
                            block,
                            runtime::ContentBlock::ToolResult {
                                is_error: false,
                                ..
                            }
                        )
                    })
            })
}

#[test]
fn http_body_disconnects_continue_saved_output_without_reexecuting_completed_tools() {
    for failure in [BodyFailure::Reset, BodyFailure::PrematureEof] {
        for kind in [
            ResponseKind::ChatDropThenContinue,
            ResponseKind::NativeDropThenContinue,
            ResponseKind::ResponsesDropThenContinue,
            ResponseKind::ToolThenDrop,
        ] {
            eprintln!("body disconnect: failure={failure:?}, kind={kind:?}");
            let env = TestEnv::new_mock("stream-disconnect");
            let provider = StreamProvider::disconnecting(kind, failure);
            check_liveness_with_provider(kind, "8", 2, true, &env, &provider);
        }
    }
}

#[test]
fn heartbeat_only_streams_replay_before_the_first_provider_event() {
    for kind in [
        ResponseKind::NativeHeartbeat,
        ResponseKind::ChatHeartbeat,
        ResponseKind::ChatAnnotations,
        ResponseKind::ResponsesHeartbeat,
    ] {
        check_liveness(kind, "2", 2, true);
    }
}

#[test]
fn interrupted_thinking_retries_the_unanswered_prompt() {
    check_liveness(ResponseKind::NativeThinkingDrop, "2", 2, true);
    check_liveness(ResponseKind::NativeThinkingEof, "2", 2, true);
}

#[test]
fn dropped_stream_continues_from_the_partial_reply() {
    for kind in [
        ResponseKind::NativeDropThenContinue,
        ResponseKind::NativeGatewayInterruptedThenContinue {
            error_type: "upstream_stream_interrupted",
            status: 502,
        },
        ResponseKind::NativeGatewayInterruptedThenContinue {
            error_type: "upstream_stream_timeout",
            status: 504,
        },
        ResponseKind::NativeGatewayInterruptedThenContinue {
            error_type: "sdk_idle_timeout",
            status: 504,
        },
        ResponseKind::ChatDropThenContinue,
        ResponseKind::ResponsesDropThenContinue,
    ] {
        check_liveness(kind, "2", 2, true);
    }
}

#[test]
fn completed_tool_is_not_rerun_when_the_stream_drops_after_it() {
    // The stream must drop after the tool finishes; an unfinished tool is
    // cancelled instead. Leave the tool ample time on a loaded runner.
    check_liveness(ResponseKind::ToolThenDrop, "8", 2, true);
}

#[test]
fn repeated_stream_drops_stop_after_bounded_continuations() {
    for kind in [
        ResponseKind::NativePartial,
        ResponseKind::ChatPartial,
        ResponseKind::ResponsesPartial,
    ] {
        check_liveness(kind, "2", 4, false);
    }
}

#[test]
fn active_provider_events_outlive_the_idle_timeout() {
    for kind in [
        ResponseKind::NativeSlow,
        ResponseKind::ChatSlow,
        ResponseKind::ResponsesSlow,
    ] {
        check_liveness(kind, "2", 1, true);
    }
}

#[test]
fn deferred_output_progress_keeps_one_request_alive_until_content_arrives() {
    check_liveness(ResponseKind::NativeDeferredOutput, "2", 1, true);
}

#[test]
fn post_tool_continuation_uses_the_configured_stream_deadline() {
    check_liveness(ResponseKind::ToolThenSlowStart, "30", 2, true);
}

#[test]
fn completed_tool_survives_an_empty_continuation_replay() {
    check_liveness(ResponseKind::ToolThenHeartbeat, "2", 3, true);
}

#[test]
fn empty_tool_continuation_reuses_history_and_finalizes_without_reexecuting_tool() {
    check_liveness(ResponseKind::ToolThenEmptyThenComplete, "2", 3, true);
}

#[test]
fn http_retries_and_stream_replay_share_one_attempt_sequence() {
    check_liveness(ResponseKind::HeartbeatAfterOverload, "2", 3, true);
    check_liveness(ResponseKind::NativeHeartbeatEofAfterOverload, "2", 3, true);
}

#[test]
fn empty_stream_replay_is_bounded_once() {
    check_liveness(ResponseKind::AlwaysHeartbeat, "2", 2, false);
}

#[test]
fn zero_read_timeout_preserves_a_long_empty_wait() {
    check_liveness(ResponseKind::FiniteHeartbeat, "0", 1, true);
}
struct ResponseCheck<'a> {
    kind: ResponseKind,
    env: &'a TestEnv,
    provider: &'a StreamProvider,
    screen: &'a str,
    exit: u32,
    log_path: &'a std::path::Path,
}

impl ResponseCheck<'_> {
    fn assert_result(&self) {
        if matches!(
            self.kind,
            ResponseKind::SplicedAttempts | ResponseKind::RetryUsageComplete
        ) {
            self.assert_spliced_accounting();
        } else if matches!(
            self.kind,
            ResponseKind::MissingModelUnavailable
                | ResponseKind::MissingModelCodeUnavailable
                | ResponseKind::MissingModelCodeOnlyUnavailable
        ) {
            self.assert_missing_model();
        } else if matches!(
            self.kind,
            ResponseKind::UsageAtStart
                | ResponseKind::ChatDoneKeepAlive
                | ResponseKind::ChatTotalOnly
                | ResponseKind::ResponsesDoneKeepAlive
        ) {
            self.assert_usage_accounting();
        } else {
            self.assert_regular_response();
        }
    }
    fn assert_spliced_accounting(&self) {
        let kind = self.kind;
        let env = self.env;
        let provider = self.provider;
        let screen = self.screen;
        let exit = self.exit;

        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            1,
            "never replay a stream after partial progress escaped"
        );
        let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
        let path = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.message_count > 0)
            .unwrap()
            .path;
        let session = runtime::Session::load_from_path(&path).unwrap();
        let assistant = session
            .messages()
            .iter()
            .rev()
            .find(|message| message.role == runtime::MessageRole::Assistant)
            .unwrap();
        let usage = assistant.usage.expect("retain the observed response usage");
        assert_eq!(usage.input_tokens, 2);
        if matches!(kind, ResponseKind::SplicedAttempts) {
            assert_ne!(exit, 0, "a spliced stream must fail: {screen}");
            assert!(
                common::screen_contains(screen, "multiple message_start"),
                "{screen}"
            );
            let saved_text: String = assistant
                .blocks
                .iter()
                .filter_map(|block| match block {
                    runtime::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                saved_text.lines().next(),
                Some("FAILED_ATTEMPT_PARTIAL"),
                "retain A before the runtime's interruption annotation"
            );
            assert!(
                !saved_text.contains("RETRY_USAGE_SUCCESS"),
                "B must never enter saved history"
            );
            assert!(
                !screen.contains("RETRY_USAGE_SUCCESS"),
                "never present B as A: {screen}"
            );
            assert_eq!(usage.cache_creation_input_tokens, 5235);
            assert_eq!(usage.cache_read_input_tokens, 124_730);
            assert_eq!(usage.output_tokens, 0);
        } else {
            assert_eq!(exit, 0, "{screen}");
            assert!(screen.contains("RETRY_USAGE_SUCCESS"), "{screen}");
            assert_eq!(usage.cache_creation_input_tokens, 0);
            assert_eq!(usage.cache_read_input_tokens, 129_965);
            assert_eq!(usage.output_tokens, 1569);
        }
    }
    fn assert_missing_model(&self) {
        let provider = self.provider;
        let screen = self.screen;
        let exit = self.exit;

        assert_ne!(exit, 0, "missing model must fail: {screen}");
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            1,
            "never retry a configuration problem"
        );
        assert!(screen.contains("model_not_found"), "{screen}");
        assert!(screen.contains("req_provider_error"), "{screen}");
        assert!(
            common::screen_contains(screen, "selected model is not available"),
            "{screen}"
        );
        assert!(!screen.contains("retry 1/8"), "{screen}");
    }
    fn assert_usage_accounting(&self) {
        let kind = self.kind;
        let env = self.env;
        let provider = self.provider;
        let screen = self.screen;
        let exit = self.exit;
        let log_path = self.log_path;

        assert_eq!(exit, 0, "{screen}");
        assert_progress_trace(log_path);
        let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
        let path = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.message_count > 0)
            .unwrap()
            .path;
        let session = runtime::Session::load_from_path(&path).unwrap();
        let usage = session
            .messages()
            .iter()
            .rev()
            .find(|message| message.role == runtime::MessageRole::Assistant)
            .unwrap()
            .usage
            .expect("persist the provider's actual usage");
        if matches!(kind, ResponseKind::ChatTotalOnly) {
            self.assert_total_only_bill(&session, &usage);
            self.assert_total_only_resume(&path);
            return;
        }
        if matches!(
            kind,
            ResponseKind::ChatDoneKeepAlive | ResponseKind::ResponsesDoneKeepAlive
        ) {
            assert_eq!(usage.input_tokens, 7, "cached input is counted separately");
            assert_eq!(usage.cache_read_input_tokens, 5);
            assert_eq!(usage.context_tokens(), Some(12));
            assert_eq!(usage.total_tokens(), 20, "never double-count cached tokens");
            assert!(usage.has_complete_token_breakdown());
        } else {
            assert_eq!(usage.input_tokens, 12);
        }
        assert_eq!(
            usage.output_tokens,
            if matches!(kind, ResponseKind::UsageAtStart) {
                7
            } else {
                8
            }
        );
        if matches!(kind, ResponseKind::UsageAtStart) {
            assert!(
                common::screen_contains(screen, "\"cost_units\":17"),
                "{screen}"
            );
            assert!(
                common::screen_contains(screen, "\"cost_currency\":\"sudo_point\""),
                "{screen}"
            );
            assert_eq!(usage.cache_creation_input_tokens, 3);
            assert_eq!(usage.cache_read_input_tokens, 5);
            assert_eq!(usage.cost_units, Some(17));
            assert_eq!(
                usage.cost_currency,
                Some(runtime::UsageCostCurrency::SudoPoint)
            );
        }
        if matches!(kind, ResponseKind::ChatDoneKeepAlive) {
            assert_eq!(
                provider.terminal_connection_state.load(Ordering::SeqCst),
                1,
                "read the independently framed usage tail after finish_reason"
            );
        }
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            1,
            "never regenerate a completed response"
        );
    }
    fn assert_total_only_bill(&self, session: &runtime::Session, usage: &runtime::TokenUsage) {
        let provider = self.provider;
        let screen = self.screen;
        let log_path = self.log_path;

        assert_eq!(usage.input_tokens, 0, "never infer input allocation");
        assert_eq!(usage.output_tokens, 0, "never infer output allocation");
        assert_eq!(
            usage.total_tokens(),
            25,
            "retain the provider's actual total"
        );
        assert_eq!(usage.reported_total_tokens, Some(25));
        assert!(!usage.has_complete_token_breakdown());
        assert!(runtime::UsageTracker::from_session(session)
            .current_context_usage()
            .is_none());
        assert!(usage
            .estimate_cost_usd_with_pricing(runtime::ModelPricing::default_sonnet_tier())
            .is_none());
        assert!(
            common::screen_contains(screen, "\"total_tokens\":25"),
            "{screen}"
        );
        assert!(
            common::screen_contains(screen, "\"token_breakdown_complete\":false"),
            "{screen}"
        );
        assert!(
            !common::screen_contains(screen, "\"cost_units\":null"),
            "unknown bills stay omitted"
        );
        assert!(
            !common::screen_contains(screen, "\"cost_currency\":null"),
            "unknown currencies stay omitted"
        );
        assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
        let events: Vec<Value> = std::fs::read_to_string(log_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(events.iter().any(|event| event["event"] == "response_usage"
            && event["attributes"]["reported_total_tokens"] == 25));
    }
    fn assert_total_only_resume(&self, path: &std::path::Path) {
        let env = self.env;
        let provider = self.provider;
        // A second real CLI process must restore the total-only receipt,
        // add a fully allocated response, and recover its context anchor.
        let mut resumed = env.spawn_with_env(&["--permission-mode", "read-only", "--resume"], &[]);
        common::expect_input_line_cleared(&resumed, env.timeout(), "resumed usage prompt");
        let marker = common::turn_status_marker(&resumed);
        resumed.send("Continue the stream result").unwrap();
        common::expect_input_line(
            &resumed,
            "Continue the stream result",
            env.timeout(),
            "resume input",
        );
        resumed.send("\r").unwrap();
        common::expect_screen(
            &resumed,
            |_| {
                runtime::Session::load_from_path(path).is_ok_and(|session| {
                    session
                        .messages()
                        .iter()
                        .filter(|message| message.role == runtime::MessageRole::Assistant)
                        .count()
                        == 2
                })
            },
            env.timeout(),
            "persist the resumed response",
        );
        common::expect_turn_complete_after(
            &resumed,
            &marker,
            env.timeout(),
            "resumed turn complete",
        );
        resumed.send("/exit").unwrap();
        common::expect_input_line(&resumed, "/exit", env.timeout(), "exit input");
        resumed.send("\r").unwrap();
        assert_eq!(resumed.expect_eof().unwrap(), 0);
        let restored = runtime::Session::load_from_path(path).unwrap();
        assert_eq!(
            restored
                .messages()
                .iter()
                .filter(|message| message.role == runtime::MessageRole::Assistant)
                .count(),
            2,
            "resume must update the original transcript"
        );
        let tracker = runtime::UsageTracker::from_session(&restored);
        assert_eq!(tracker.cumulative_usage().total_tokens(), 45);
        assert_eq!(tracker.cumulative_usage().known_total_tokens(), 20);
        assert!(!tracker.cumulative_usage().has_complete_token_breakdown());
        assert_eq!(tracker.current_context_usage(), Some(12));
        assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
    }
    fn assert_completed_response(&self) {
        if matches!(self.kind, ResponseKind::HistoryMigration) {
            assert!(!self.screen.contains("do-not-render-provider-text"));
            assert!(!self.screen.contains("(1/800 turns)"));
            let (path, _) = capture_session_paths(self.env);
            let saved = std::fs::read_to_string(path).unwrap();
            assert!(saved.contains("STREAM_BODY_VERIFIED"));
            assert!(!saved.contains("Restoring conversation history"));
            assert!(!saved.contains("Conversation history restored"));
        }
        let kind = self.kind;
        let provider = self.provider;
        let screen = self.screen;
        let exit = self.exit;

        assert_eq!(exit, 0, "{screen}");
        assert!(screen.contains("STREAM_BODY_VERIFIED"), "{screen}");
        if matches!(kind, ResponseKind::DelayedTerminal) {
            assert_eq!(provider.terminal_connection_state.load(Ordering::SeqCst), 1,
                "client must read a separately framed message_stop, not close immediately on stop_reason");
        }
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            if matches!(
                kind,
                ResponseKind::EmptyThenComplete
                    | ResponseKind::EmptyThinkingThenComplete
                    | ResponseKind::OverloadedThenComplete
            ) {
                2
            } else {
                1
            },
            "only a response with no usable content should be regenerated, once"
        );
        if matches!(
            kind,
            ResponseKind::EmptyThenComplete | ResponseKind::EmptyThinkingThenComplete
        ) {
            let bodies = provider.bodies.lock().unwrap();
            assert_eq!(
                bodies[0], bodies[1],
                "an empty response retries the original complete wire request"
            );
        }
    }
    fn assert_regular_response(&self) {
        let kind = self.kind;
        let provider = self.provider;
        let screen = self.screen;
        let exit = self.exit;
        let log_path = self.log_path;
        if matches!(
            kind,
            ResponseKind::Complete
                | ResponseKind::HistoryMigration
                | ResponseKind::StopReasonOnly
                | ResponseKind::DelayedTerminal
                | ResponseKind::StopReasonKeepAlive
                | ResponseKind::EmptyThenComplete
                | ResponseKind::EmptyThinkingThenComplete
                | ResponseKind::OverloadedThenComplete
        ) {
            self.assert_completed_response();
        } else if matches!(
            kind,
            ResponseKind::InvalidRequestWithStatusDigits | ResponseKind::MissingModel
        ) {
            assert_ne!(exit, 0, "provider error must fail the turn: {screen}");
            let squeezed: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(
                squeezed.contains("apireturned"),
                "the real provider error must reach the CLI: {screen}"
            );
            assert_eq!(
                common::model_unavailable_in_screen(screen),
                matches!(kind, ResponseKind::MissingModel),
                "availability must follow the HTTP status, not digits in a diagnostic ID: {screen}"
            );
            assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
        } else if kind.is_refused() {
            assert_ne!(exit, 0, "a refused turn cannot succeed: {screen}");
            assert_refusal_screen(screen);
            assert_eq!(
                provider.requests.load(Ordering::SeqCst),
                1,
                "a refusal must never be retried"
            );
            assert_refusal_trace(log_path);
            let (path, _) = capture_session_paths(self.env);
            let session = runtime::Session::load_from_path(&path).unwrap();
            assert!(session
                .messages()
                .iter()
                .any(|message| message.role == runtime::MessageRole::User));
            let assistant: Vec<_> = session
                .messages()
                .iter()
                .filter(|message| message.role == runtime::MessageRole::Assistant)
                .collect();
            if matches!(kind, ResponseKind::RefusedAfterText) {
                assert_eq!(assistant.len(), 1);
                assert!(assistant[0].blocks.iter().any(|block| matches!(
                    block,
                    runtime::ContentBlock::Text { text } if text.contains("STREAM_BODY_VERIFIED")
                )));
            } else {
                assert!(
                    assistant.is_empty(),
                    "a refusal before output must leave the input unanswered"
                );
            }
        } else if matches!(
            kind,
            ResponseKind::AlwaysEmpty | ResponseKind::AlwaysEmptyThinking
        ) {
            assert_ne!(
                exit, 0,
                "two empty responses cannot complete a turn: {screen}"
            );
            assert!(
                screen.contains("assistant stream produced no content"),
                "{screen}"
            );
            assert_eq!(
                provider.requests.load(Ordering::SeqCst),
                2,
                "empty response recovery must be bounded"
            );
        } else {
            assert_ne!(exit, 0, "a partial body cannot complete a turn: {screen}");
            assert!(
                screen.contains("incomplete") || screen.contains("truncated"),
                "{screen}"
            );
        }
    }
}

fn read_stream_request(socket: &mut TcpStream) -> Option<(String, Vec<u8>, RoutingHeaders)> {
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut input = BufReader::new(socket.try_clone().unwrap());
    let mut first = String::new();
    if input.read_line(&mut first).unwrap_or(0) == 0 {
        return None;
    }
    let mut length = 0;
    let mut ids = RoutingHeaders::default();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).unwrap_or(0) == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if key.eq_ignore_ascii_case("x-session-id") {
                ids.session_ids.push(value.trim().to_owned());
            } else if key.eq_ignore_ascii_case("x-request-id") {
                ids.request_ids.push(value.trim().to_owned());
            }
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).unwrap();

    Some((first, body, ids))
}

fn stream_body_for(kind: ResponseKind, index: usize) -> String {
    let empty = matches!(
        kind,
        ResponseKind::AlwaysEmpty | ResponseKind::AlwaysEmptyThinking
    ) || (matches!(
        kind,
        ResponseKind::EmptyThenComplete | ResponseKind::EmptyThinkingThenComplete
    ) && index == 0)
        || (matches!(kind, ResponseKind::ToolThenEmptyThenComplete) && index == 1);
    let mut body = refusal_body(kind)
        .unwrap_or_else(|| response_body(!matches!(kind, ResponseKind::Interrupted), empty));
    body = adjust_stream_body(kind, index, body);
    if matches!(kind, ResponseKind::HistoryMigration) {
        let mut prefix = String::new();
        for (phase, completed) in [
            ("replaying", 0),
            ("replaying", 1),
            ("replaying", 2),
            ("replaying", 3),
            ("replaying", 4),
            ("replaying", 5),
            ("replaying", 6),
            ("replaying", 7),
            ("replaying", 8),
            ("replaying", 400),
            ("history_restored", 800),
        ] {
            mock_anthropic_service::append_sse(
                &mut prefix,
                "ping",
                json!({"type":"ping","sudoapi_history":{
                    "phase":phase,"completed_turns":completed,"total_turns":800,"extra":"do-not-render-provider-text"
                }}),
            );
        }
        body.insert_str(0, &prefix);
    }
    if empty
        && matches!(
            kind,
            ResponseKind::AlwaysEmptyThinking | ResponseKind::EmptyThinkingThenComplete
        )
    {
        let boundary = body.find("event: message_delta").unwrap();
        body.insert_str(boundary, "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
    }
    if matches!(
        kind,
        ResponseKind::StopReasonOnly | ResponseKind::StopReasonKeepAlive
    ) {
        // The provider adapter stops reading after stop_reason. A
        // message_stop in a later packet is therefore never seen.
        let end = body.find("event: message_stop").unwrap();
        body.truncate(end);
    }

    body
}

fn adjust_stream_body(kind: ResponseKind, index: usize, mut body: String) -> String {
    match kind {
                    ResponseKind::SplicedAttempts | ResponseKind::RetryUsageComplete => {
                        let fixture: Value = serde_json::from_str(include_str!(
                            "../../../test-fixtures/retry_usage_stream.json"
                        )).unwrap();
                        let mut events = fixture["events"].as_array().unwrap().clone();
                        if matches!(kind, ResponseKind::RetryUsageComplete) {
                            events.remove(0);
                        } else {
                            // Partial progress from A must remain visible, but
                            // must never be silently joined to response B.
                            events.splice(1..1, [
                                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"FAILED_ATTEMPT_PARTIAL"}}),
                                json!({"type":"content_block_stop","index":0}),
                            ]);
                        }
                        body = events.iter().fold(String::new(), |mut fixture_text, event| {
mock_anthropic_service::append_sse(&mut fixture_text, event["type"].as_str().unwrap(), event);
fixture_text
});
                    }
                    ResponseKind::GeminiCapture => body = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"STREAM_BODY_VERIFIED\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":8}}\n\n".to_string(),
                    ResponseKind::SignedCapture => body = signed_capture_body(),
                    ResponseKind::CaptureDistinct => {
                        body = padded_capture_body(&format!("ARCHIVE_CAPTURE_{index:02}_"), (index + 1) * 17);
                    }
                    ResponseKind::CapturePaced => {
                        body = padded_capture_body("SSE_LOG_ONLY_PADDING", 512);
                    }
                    ResponseKind::CaptureBurst => {
                        body = padded_capture_body("SSE_BURST_CAPTURE_PADDING", 8192);
                    }
                    ResponseKind::CaptureIdleGaps => {
                        body = padded_capture_body("CAPTURE_REARM_SENTINEL", 16);
                    }
                    ResponseKind::UsageAtStart => {
                        body = body.replace(
                            "\"input_tokens\":12,\"output_tokens\":0",
                            "\"input_tokens\":12,\"output_tokens\":7,\"cache_creation_input_tokens\":3,\"cache_read_input_tokens\":5,\"cost_units\":17,\"cost_currency\":\"sudo_point\"",
                        ).replace("\"output_tokens\":8", "\"output_tokens\":0");
                    }
                    ResponseKind::ChatDoneKeepAlive | ResponseKind::ChatTotalOnly => {
                        body = concat!(
                            "data: {\"id\":\"chat\",\"choices\":[{\"delta\":{\"content\":\"STREAM_BODY_VERIFIED\"}}]}\n\n",
                            "data: {\"id\":\"chat\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: {\"id\":\"chat\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
                            "data: [DONE]\n\n",
                        ).into();
                        if matches!(kind, ResponseKind::ChatTotalOnly) && index == 0 {
                            body = body.replace(
                                "\"prompt_tokens\":12,\"completion_tokens\":8",
                                "\"prompt_tokens\":0,\"completion_tokens\":0,\"total_tokens\":25",
                            );
                        }
                        if matches!(kind, ResponseKind::ChatDoneKeepAlive) {
                            body = body.replace(
                                "\"prompt_tokens\":12,\"completion_tokens\":8",
                                "\"prompt_tokens\":12,\"completion_tokens\":8,\"total_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":5}",
                            );
                        }
                    }
                    ResponseKind::ResponsesDoneKeepAlive => {
                        body = concat!(
                            "event: response.created\ndata: {\"id\":\"response\",\"model\":\"sonnet\"}\n\n",
                            "event: response.output_text.delta\ndata: {\"delta\":\"STREAM_BODY_VERIFIED\"}\n\n",
                            "event: response.output_text.done\ndata: {}\n\n",
                            "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":8,\"total_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":5}}}}\n\n",
                        ).into();
                    }
                    _ => {}
                }

    body
}

fn write_stream_response(
    socket: &mut TcpStream,
    kind: ResponseKind,
    response: &str,
    terminal_state: &AtomicUsize,
    stop: &AtomicBool,
    release: &AtomicUsize,
) {
    if matches!(kind, ResponseKind::HistoryMigration) {
        // The first visible 10% milestone takes longer than the two-second idle budget.
        for frame in response.split_inclusive("\n\n") {
            if socket.write_all(frame.as_bytes()).is_err() {
                return;
            }
            if frame.contains("sudoapi_history") {
                thread::sleep(Duration::from_millis(350));
            }
        }
        return;
    }
    if matches!(kind, ResponseKind::CaptureIdleGaps) {
        socket.set_nodelay(true).unwrap();
        let size = response.len().div_ceil(3);
        for (part, bytes) in response.as_bytes().chunks(size).enumerate() {
            if socket.write_all(bytes).is_err() {
                break;
            }
            if part < 2 {
                while !stop.load(Ordering::SeqCst) && release.load(Ordering::SeqCst) <= part {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        return;
    }
    if matches!(kind, ResponseKind::CapturePaced) {
        socket.set_nodelay(true).unwrap();
        for bytes in response.as_bytes().chunks(1024) {
            if socket.write_all(bytes).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        return;
    }
    if matches!(kind, ResponseKind::SignedCapture) {
        // Split a UTF-8 code point and the terminal frame across
        // separate packets; capture must preserve their raw bytes.
        let split = response.find("诊断").unwrap() + 1;
        let tail = response.find("event: message_stop").unwrap();
        let bytes = response.as_bytes();
        socket.write_all(&bytes[..split]).unwrap();
        thread::sleep(Duration::from_millis(20));
        socket.write_all(&bytes[split..tail]).unwrap();
        thread::sleep(Duration::from_millis(20));
        let _ = socket.write_all(&bytes[tail..]);
        return;
    }
    if matches!(kind, ResponseKind::DelayedTerminal) {
        let split = response.find("event: message_stop").unwrap();
        socket.write_all(&response.as_bytes()[..split]).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let closed = peer_closed(socket);
        terminal_state.store(if closed { 2 } else { 1 }, Ordering::SeqCst);
        let _ = socket.write_all(&response.as_bytes()[split..]);
        return;
    }
    if matches!(
        kind,
        ResponseKind::ChatDoneKeepAlive | ResponseKind::ChatTotalOnly
    ) {
        let split = response
            .find("data: {\"id\":\"chat\",\"choices\":[],\"usage\"")
            .unwrap();
        socket.write_all(&response.as_bytes()[..split]).unwrap();
        // Observe that the client stays connected after the
        // logical stop, before sending the separate usage tail.
        socket
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let closed = peer_closed(socket);
        terminal_state.store(if closed { 2 } else { 1 }, Ordering::SeqCst);
        let _ = socket.write_all(&response.as_bytes()[split..]);
    } else {
        let _ = socket.write_all(response.as_bytes());
    }
    if matches!(
        kind,
        ResponseKind::StopReasonKeepAlive
            | ResponseKind::ChatDoneKeepAlive
            | ResponseKind::ChatTotalOnly
            | ResponseKind::ResponsesDoneKeepAlive
    ) {
        // Keep the HTTP body open after a logical/protocol stop.
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        while !stop.load(Ordering::SeqCst) && !peer_closed(socket) {}
    }
}

impl ResponseKind {
    fn is_liveness_fixture(self) -> bool {
        matches!(
            self,
            ResponseKind::NativeHeartbeat
                | ResponseKind::NativeThinkingDrop
                | ResponseKind::NativeThinkingEof
                | ResponseKind::ChatHeartbeat
                | ResponseKind::ChatAnnotations
                | ResponseKind::ResponsesHeartbeat
                | ResponseKind::AlwaysHeartbeat
                | ResponseKind::HeartbeatAfterOverload
                | ResponseKind::NativeHeartbeatEofAfterOverload
                | ResponseKind::ToolThenHeartbeat
                | ResponseKind::ToolThenSlowStart
                | ResponseKind::ToolThenEmptyThenComplete
                | ResponseKind::NativePartial
                | ResponseKind::ChatPartial
                | ResponseKind::ResponsesPartial
                | ResponseKind::NativeDropThenContinue
                | ResponseKind::NativeGatewayInterruptedThenContinue { .. }
                | ResponseKind::ChatDropThenContinue
                | ResponseKind::ResponsesDropThenContinue
                | ResponseKind::ToolThenDrop
                | ResponseKind::NativeSlow
                | ResponseKind::NativeDeferredOutput
                | ResponseKind::ChatSlow
                | ResponseKind::ResponsesSlow
                | ResponseKind::FiniteHeartbeat
        )
    }
}

fn liveness_frames(
    kind: ResponseKind,
    texts: [&str; 3],
    tool_turn: bool,
    tool_then_drop: bool,
) -> (String, Vec<String>, String) {
    let mut prefix = String::new();
    let mut tail: String;
    let mut deltas = Vec::new();
    match kind.api_format() {
        Some("openai-completions") => {
            for text in texts {
                deltas.push(format!(
                    "data: {}\n\n",
                    json!({"id":"chat","choices":[{"delta":{"content":text}}]})
                ));
            }
            tail = "data: {\"id\":\"chat\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"chat\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\ndata: [DONE]\n\n".into();
        }
        Some("openai-responses") => {
            prefix =
                "event: response.created\ndata: {\"id\":\"live\",\"model\":\"sonnet\"}\n\n".into();
            for text in texts {
                deltas.push(format!(
                    "event: response.output_text.delta\ndata: {}\n\n",
                    json!({"delta":text})
                ));
            }
            tail = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":8}}}\n\n".into();
        }
        _ => {
            prefix = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"live\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"sonnet\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".into();
            for text in texts {
                deltas.push(format!("event: content_block_delta\ndata: {}\n\n", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}})));
            }
            tail = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":8}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into();
        }
    }
    if tool_turn {
        prefix = prefix[..prefix.find("event: content_block_start").unwrap()].to_owned();
        prefix.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"once\",\"name\":\"bash\",\"input\":{}}}\n\n");
        let _ = std::fmt::Write::write_fmt(
            &mut prefix,
            format_args!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":json!({"command":"sleep 3; echo once >> once.txt"}).to_string()}})
            ),
        );
        tail = tail.replace("end_turn", "tool_use");
        deltas.clear();
    }
    if tool_then_drop {
        // A complete tool call, then text that is cut off mid-response.
        prefix = prefix[..prefix.find("event: content_block_start").unwrap()].to_owned();
        prefix.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"once\",\"name\":\"bash\",\"input\":{}}}\n\n");
        let _ = std::fmt::Write::write_fmt(
            &mut prefix,
            format_args!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":json!({"command":"echo once >> once.txt"}).to_string()}})
            ),
        );
        prefix.push_str(
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        prefix.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
        deltas = deltas
            .iter()
            .map(|delta| delta.replace("\"index\":0", "\"index\":1"))
            .collect();
    }

    (prefix, deltas, tail)
}

fn liveness_diagnostic(
    kind: ResponseKind,
    cli: &pty_expect::PtySession,
    log: &std::path::Path,
) -> String {
    // Preserve the failing protocol and real retry events. A count alone
    // cannot distinguish an HTTP retry from a safe stream replay.
    let events: Vec<Value> = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| {
            event["event"].as_str().is_some_and(|name| {
                name.starts_with("request_") || name.contains("retry") || name.contains("stream")
            })
        })
        .map(|event| {
            let attrs = event["attributes"].as_object().map_or_default(|attrs| {
                attrs
                    .iter()
                    .filter(|(key, _)| {
                        matches!(
                            key.as_str(),
                            "attempt" | "status" | "error" | "reason" | "elapsed_ms" | "request_id"
                        )
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<serde_json::Map<_, _>>()
            });
            json!({"event": event["event"], "attributes": attrs})
        })
        .take(64)
        .collect();
    format!(
        "kind={kind:?}; events={events:?}\n{}",
        common::screen_tail(cli, 6000)
    )
}

impl ResponseCheck<'_> {
    fn assert_liveness_replay(
        &self,
        bodies: &[Value],
        expected_requests: usize,
        is_tool: bool,
        continues: bool,
    ) {
        let kind = self.kind;
        if matches!(kind, ResponseKind::ToolThenEmptyThenComplete) {
            assert_eq!(bodies.len(), 3);
            assert!(bodies[1]["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty()));
            assert!(bodies[2]["tools"].is_null());
            assert!(bodies[2]["tool_choice"].is_null());
            let mut expected = bodies[1].clone();
            expected.as_object_mut().unwrap().remove("tools");
            expected.as_object_mut().unwrap().remove("tool_choice");
            // With no tool prefix, the provider makes the static system block
            // global; this is the same cache policy as the original fallback.
            assert!(expected["system"][0]["cache_control"]
                .get("scope")
                .is_none());
            expected["system"][0]["cache_control"]["scope"] = json!("global");
            let history = expected["messages"].as_array_mut().unwrap();
            let breakpoint = history.last_mut().unwrap()["content"]
                .as_array_mut()
                .unwrap()
                .last_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("cache_control")
                .expect("the original final message has its cache breakpoint");
            let messages = bodies[2]["messages"].as_array().unwrap();
            assert_eq!(messages.len(), history.len() + 1);
            let final_prompt = messages.last().unwrap();
            assert_eq!(final_prompt["role"], "user");
            let blocks = final_prompt["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["cache_control"], breakpoint);
            let text = blocks[0]["text"].as_str().unwrap();
            assert!(text.starts_with("The previous tool execution is complete."));
            assert!(text.contains("Do not call tools."));
            history.push(final_prompt.clone());
            assert_eq!(
            expected, bodies[2],
            "only tools, the appended final prompt and the existing cache-boundary policy change"
        );
        } else if continues {
            // A continuation is a new request built from the saved partial
            // reply, never a resend of the request whose stream dropped.
            assert_ne!(bodies[0], bodies[1], "a continuation is never a resend");
            let continuation_body = bodies[1].to_string();
            assert!(
                continuation_body.contains("STREAM_BODY_VERIFIED"),
                "the continuation carries the partial reply: {continuation_body}"
            );
            if !is_tool {
                assert!(
                    continuation_body.contains("cut off by a connection error"),
                    "the model is told to continue: {continuation_body}"
                );
            }
        } else if expected_requests > 1 {
            let first = usize::from(is_tool);
            assert!(
                bodies[first..].iter().all(|body| body == &bodies[first]),
                "safe replay must preserve the request bytes"
            );
            if matches!(kind, ResponseKind::NativeHeartbeat) {
                assert_eq!(
                    request_evidence::accepted_requests(self.log_path, &["/messages"]),
                    bodies
                );
            }
        }
    }
    fn assert_liveness_completion(
        &self,
        bodies: &[Value],
        is_tool: bool,
        always_drops: bool,
        interactive: bool,
    ) {
        let kind = self.kind;
        let env = self.env;
        let screen = self.screen;
        let log_path = self.log_path;
        if matches!(
            kind,
            ResponseKind::NativeThinkingDrop | ResponseKind::NativeThinkingEof
        ) {
            assert!(
                common::screen_contains(screen, "continuing (1/3)"),
                "{screen}"
            );
            let (path, _) = capture_session_paths(env);
            let session = runtime::Session::load_from_path(path).unwrap();
            assert_eq!(session.messages().len(), 2, "one prompt and one answer");
            let usage = runtime::UsageTracker::from_session(&session).cumulative_usage();
            assert_eq!(usage.input_tokens, 24, "preserve both usage receipts");
            assert_eq!(usage.output_tokens, 8);
        }
        if is_tool {
            assert_eq!(
                std::fs::read_to_string(env.workspace_root().join("once.txt")).unwrap(),
                "once\n",
                "completed tools are never executed twice"
            );
            assert!(bodies[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))));
        }
        if always_drops {
            assert!(
                common::screen_contains(screen, "continuing (3/3)"),
                "{screen}"
            );
            assert!(common::screen_contains(screen, "automatic replay disabled"));
        }
        if kind.drops_once() && interactive {
            assert!(
                common::screen_contains(screen, "continuing (1/3)"),
                "{screen}"
            );
            assert_eq!(
                screen.matches("STREAM_BODY_VERIFIED").count(),
                1,
                "partial output is not repeated: {screen}"
            );
        }
        if matches!(
            kind,
            ResponseKind::HeartbeatAfterOverload | ResponseKind::NativeHeartbeatEofAfterOverload
        ) {
            assert!(
                common::screen_contains(screen, "retry 2/8"),
                "one shared retry sequence: {screen}"
            );
            let events: Vec<_> = std::fs::read_to_string(log_path)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect();
            let attempts: Vec<_> = events
                .iter()
                .filter(|event| event["event"] == "request_started")
                .map(|event| event["attributes"]["attempt"].as_u64().unwrap())
                .collect();
            assert_eq!(attempts, [1, 2, 3]);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["event"] == "request_debug"
                        && event["attributes"]["body"].is_object())
                    .count(),
                1
            );
        }
    }
}

fn seed_old_response_logs(directory: &std::path::Path, old_logs: usize) {
    if old_logs > 0 {
        std::fs::create_dir_all(directory).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&vec![b'x'; 64 * 1024]).unwrap();
        let old_body = encoder.finish().unwrap();
        for index in 0..old_logs {
            std::fs::write(directory.join(format!("old-{index}.sse.gz")), &old_body).unwrap();
        }
    }
}
