#![cfg(feature = "mailbox")]

#[path = "../../engine-host/tests/common/mod.rs"]
mod common;

use a2a::session::{SessionEndpoint, SessionPayload, SessionSide};
use a2a::session_io::SessionMailbox;
use kernel::core::agents::registry::AgentDescriptor;
use kernel::kernel::{Kernel, OperationContext};
use runtime::zone_context::ENV_NEXUS_RESOURCE_SCOPE;
use runtime::{FsBackend, KernelFsBackend};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A planted descriptor whose resource scope admits the daemon mail world —
/// the `/agents` chat-list indexes and the flat `/conversations` transcript
/// store they point into — so the fail-closed zone contract lets an external
/// peer mailbox drive the delivery this suite asserts.
fn planted(name: &str) -> AgentDescriptor {
    let mut descriptor = AgentDescriptor {
        pid: format!("pid-{name}"),
        name: name.to_string(),
        owner_id: "test-owner".to_string(),
        zone_id: "root".to_string(),
        ..AgentDescriptor::default()
    };
    descriptor.labels.insert(
        ENV_NEXUS_RESOURCE_SCOPE.to_string(),
        json!({
            "schema_version": 1,
            "zone_id": "root",
            "rules": [
                {"capability": "zone.data.read", "resource_prefixes": ["/agents", "/conversations"]},
                {"capability": "zone.data.write", "resource_prefixes": ["/agents", "/conversations"]}
            ]
        })
        .to_string(),
    );
    descriptor
}

fn call(kernel: &Kernel, method: &str, payload: &Value) -> Value {
    let ctx = OperationContext::new("test-owner", "root", false, Some("operator"), false);
    let bytes = kernel
        .dispatch_rust_call(
            "managed_agent",
            method,
            payload.to_string().as_bytes(),
            &ctx,
        )
        .expect("managed-agent installed")
        .expect("managed call succeeds");
    serde_json::from_slice(&bytes).unwrap()
}

fn send(mailbox: &SessionMailbox<Kernel>, message: Value) {
    mailbox.send(SessionPayload::Rpc { message }).unwrap();
}

#[track_caller]
fn until(
    mailbox: &SessionMailbox<Kernel>,
    predicate: impl Fn(&Value) -> bool,
) -> (Value, Vec<Value>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match mailbox.receive(100).unwrap() {
            Some(SessionPayload::Rpc { message }) => {
                if predicate(&message) {
                    return (message, seen);
                }
                assert!(
                    message.get("error").is_none(),
                    "unexpected RPC failure: {message}"
                );
                seen.push(message);
            }
            Some(SessionPayload::Closed { reason }) => {
                panic!("session closed: {reason}; seen: {seen:?}")
            }
            None => {}
        }
    }
    panic!("timed out waiting for session message; seen: {seen:?}")
}

fn assert_runtime_state(kernel: &Kernel, pid: &Value, expected: &str, reason: Option<&str>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = call(kernel, "get_session_v1", &json!({"session_id":pid}));
        if state["state"] == expected && state["reason"].as_str() == reason {
            eprintln!("RUNTIME_STATE_PROOF state={expected} reason={reason:?} pid={pid}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected runtime state {expected} ({reason:?}); actual: {state}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_status(
    mailbox: &SessionMailbox<Kernel>,
    sid: &str,
    state: &str,
    reason: Option<&str>,
) -> Value {
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"runtime-status","method":"_sudocode/session/status",
        "params":{"sessionId":sid}}),
    );
    let (reply, _) = until(mailbox, |message| message["id"] == "runtime-status");
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(reply["result"]["foreground"]["state"], state, "{reply}");
    assert_eq!(
        reply["result"]["foreground"]["waiting_for"],
        reason.map_or(Value::Null, |reason| json!(reason)),
        "{reply}"
    );
    reply["result"].clone()
}

struct HeldSend {
    path: String,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl kernel::core::dispatch::NativeInterceptHook for HeldSend {
    fn name(&self) -> &'static str {
        "runtime-state-held-send"
    }

    fn mutating_path_suffixes(&self) -> &'static [&'static str] {
        &["/transcript"]
    }

    fn on_pre(
        &self,
        context: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        if let kernel::core::dispatch::HookContext::Write(write) = context {
            if write.path == self.path {
                self.entered.send(()).map_err(|error| error.to_string())?;
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(30))
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(kernel::core::dispatch::HookOutcome::Pass)
    }
}

struct ReleaseSend(std::sync::mpsc::Sender<()>);
impl Drop for ReleaseSend {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn assert_direct_send_state(
    kernel: &Arc<Kernel>,
    mailbox: &SessionMailbox<Kernel>,
    sid: &str,
    pid: &Value,
) {
    let path = a2a::conversation_transcript_path(&a2a::conversation_id("worker", "held-peer"));
    common::provision_stream_transcript(kernel, &path);
    let (entered, waiting) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let hook = kernel
        .enlist_hook_only_service("runtime-state-held-send")
        .unwrap();
    kernel.register_service_hook(
        &hook,
        Box::new(HeldSend {
            path: path.clone(),
            entered,
            release: std::sync::Mutex::new(released),
        }),
    );
    let release = ReleaseSend(release);
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"direct-state", "method":"_sudocode/a2a/send",
        "params":{"sessionId":sid,"to":"held-peer","message":"DIRECT_STATE_DELIVERED","summary":"lifecycle proof"}}),
    );
    waiting
        .recv_timeout(Duration::from_secs(10))
        .expect("the real send reached the held write");
    assert_runtime_state(kernel, pid, "busy", None);
    let status = assert_status(mailbox, sid, "running", None);
    assert!(status["background"]["tool_operations"].as_u64().unwrap() > 0);
    drop(release);
    let (reply, _) = until(mailbox, |message| message["id"] == "direct-state");
    assert!(reply.get("error").is_none(), "{reply}");
    assert_runtime_state(kernel, pid, "ready", None);
    let status = assert_status(mailbox, sid, "idle", None);
    assert_eq!(status["background"]["tool_operations"], 0);
    let bytes = kernel::kernel::syscall::KernelSyscall::sys_read(
        &**kernel,
        &path,
        &common::user_ctx(),
        0,
        0,
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&bytes.data.unwrap()).contains("DIRECT_STATE_DELIVERED"));
}

#[test]
fn cohost_waits_for_permission_cancels_and_runs_the_next_turn() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let service = rt
        .block_on(mock_anthropic_service::MockAnthropicService::spawn())
        .unwrap();
    let config_home = tempfile::tempdir().unwrap();
    write_scripted_cohost_config(config_home.path());
    std::env::set_var("SUDO_CODE_CONFIG_HOME", config_home.path());
    let kernel = Arc::new(Kernel::new());
    managed_agent::install_managed_agent_with_spawn(
        &kernel,
        Arc::new(engine_acp::managed_agent::SudoCodeSpawnAdapter {
            authenticated_senders: false,
            peer_storage: a2a::PeerStorage::Legacy,
        }),
    )
    .unwrap();
    common::mount_agent_world(&kernel);
    let _model = common::mount_model(&kernel, "anthropic", &service.base_url(), "test-cohost-key");
    a2a::install_a2a_stamp_hook(&kernel, true).unwrap();
    let path = a2a::conversation_transcript_path(&a2a::conversation_id("worker", "operator"));
    common::provision_stream_transcript(&kernel, &path);
    exercise_live_cohost_attachment(&kernel);
    let started = start_scripted_worker(&kernel, "worker");
    let (mailbox, created) = open_scripted_controller(&kernel, &started);
    let sid = created["result"]["sessionId"].as_str().unwrap();
    assert_runtime_state(&kernel, &started["session_id"], "ready", None);
    assert_status(&mailbox, sid, "idle", None);
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"direct-mode", "method":"session/setPermissionMode",
        "params":{"sessionId":sid,"permissionMode":"danger-full-access"}}),
    );
    until(&mailbox, |message| message["id"] == "direct-mode");
    let before_direct = rt.block_on(service.captured_requests()).len();
    assert_direct_send_state(&kernel, &mailbox, sid, &started["session_id"]);
    assert_eq!(
        rt.block_on(service.captured_requests()).len(),
        before_direct,
        "a direct send must not start a model turn"
    );
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"restore-mode", "method":"session/setPermissionMode",
        "params":{"sessionId":sid,"permissionMode":"prompt"}}),
    );
    until(&mailbox, |message| message["id"] == "restore-mode");
    let fs = KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &AgentDescriptor {
            pid: format!("pid-{}", started["session_id"].as_str().unwrap()),
            name: "worker".to_string(),
            owner_id: "test-owner".to_string(),
            zone_id: "root".to_string(),
            ..AgentDescriptor::default()
        },
        format!(
            "/proc/{}/workspace",
            started["session_id"].as_str().unwrap()
        ),
    );
    assert_cohost_permission_turns(&mailbox, &kernel, &started, &fs, sid);
    let (peer_path, _peer) = exercise_cohost_peer_input(&mailbox, &kernel, &fs, sid);
    assert_cohost_question_turns(&mailbox, &kernel, &started, sid);
    // Only `send` reaches a peer. The peer's turn above answered in prose and called
    // no tool, and two complete turns have run since, so anything the session would
    // ever deliver for it is in the conversation by now: nothing from the worker is.
    let delivered = common::wait_for_agent_reply(
        &kernel,
        &peer_path,
        &OperationContext::new("test-owner", "root", false, Some("peer"), false),
        "worker",
        Duration::from_millis(500),
    );
    assert!(
        delivered.is_none(),
        "a turn's prose was delivered to the peer: {delivered:?}"
    );
    assert_parallel_question_progress(&mailbox, &kernel, &started, &fs, sid);
    assert_child_controller_permissions(&mailbox, &kernel, &started, &fs, sid, &rt, &service);
    let failed = exercise_failed_peer_delivery(&kernel, fs, &rt, &service);
    exercise_cohost_context_questions(&kernel, &rt, &service);

    failed
        .mailbox
        .send(SessionPayload::Closed {
            reason: "failed controller disconnected".into(),
        })
        .unwrap();
    mailbox
        .send(SessionPayload::Closed {
            reason: "controller disconnected".into(),
        })
        .unwrap();
    await_terminated_cohost_processes(
        &kernel,
        &[&started["session_id"], &failed.started["session_id"]],
    );
}

fn write_scripted_cohost_config(config_home: &std::path::Path) {
    std::fs::write(config_home.join("sudocode.json"), json!({
        "auth_modes":{"api-key":{"anthropic":{"baseUrl":"nexus:///model","apiKey":"test-cohost-key"}}},
        "models":{
            "scripted":{"alias":"scripted","name":"Scripted", "input":["text"],"providers":{"api-key":{"provider":"anthropic","model":"claude-sonnet-4-6"}}},
            "claude-sonnet":{"alias":"claude-sonnet","name":"Scripted child", "input":["text"],"providers":{"api-key":{"provider":"anthropic","model":"claude-sonnet-4-6"}}}
        }
    }).to_string()).unwrap();
}

fn start_scripted_worker(kernel: &Arc<Kernel>, name: &str) -> Value {
    start_scripted_worker_with_protocol(kernel, name, None)
}

fn start_scripted_worker_with_protocol(
    kernel: &Arc<Kernel>,
    name: &str,
    protocol: Option<&str>,
) -> Value {
    let seeded = common::managed_session::seed_managed_session(
        kernel,
        &common::make_desc("seed", name, "scripted"),
    );
    call(
        kernel,
        "start_session_v1",
        &json!({"agent_id":name,"model":"scripted","session_protocol":protocol,
            "resume_session_id":seeded.resume_session_id}),
    )
}

fn exercise_live_cohost_attachment(kernel: &Arc<Kernel>) {
    let protocol = a2a::session::LIVE_SESSION_PROTOCOL;
    let started = start_scripted_worker_with_protocol(kernel, "live-worker", Some(protocol));
    let endpoint: SessionEndpoint =
        serde_json::from_value(started["session_endpoint"].clone()).unwrap();
    assert_eq!(endpoint.protocol, protocol);
    assert_eq!(endpoint.transcript, "");
    let session = &started["session_id"];
    let channel = &endpoint.channel_id;
    let accepted = call(
        kernel,
        "session_submit_v1",
        &json!({
            "session_id":session,"channel_id":channel,"sequence":1,
            "payload":{"type":"rpc","message":{"jsonrpc":"2.0","id":"live-init","method":"initialize",
                "params":{"protocolVersion":1,"clientCapabilities":{}}}}
        }),
    );
    assert_eq!(accepted["accepted_sequence"], 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut cursor = 0;
    loop {
        let reply: a2a::session_live::ReadSessionResponse = serde_json::from_value(call(
            kernel,
            "session_read_v1",
            &json!({
                "session_id":session,"channel_id":channel,"after_sequence":cursor,"timeout_ms":500
            }),
        ))
        .unwrap();
        assert!(!reply.resync_required);
        if let Some(message) = reply.frames.iter().find_map(|frame| match &frame.payload {
            SessionPayload::Rpc { message } if message["id"] == "live-init" => Some(message),
            _ => None,
        }) {
            assert_eq!(message["result"]["protocolVersion"], 1, "{message}");
            break;
        }
        cursor = reply.latest_sequence;
        assert!(
            Instant::now() < deadline,
            "live cohost returned no initialize result"
        );
    }
    call(
        kernel,
        "session_submit_v1",
        &json!({"session_id":session,"channel_id":channel,
        "sequence":2,"payload":{"type":"closed","reason":"controller finished"}}),
    );
    await_terminated_cohost_processes(kernel, &[session]);
}

fn exercise_cohost_context_questions(
    kernel: &Arc<Kernel>,
    rt: &tokio::runtime::Runtime,
    service: &mock_anthropic_service::MockAnthropicService,
) {
    let started = start_scripted_worker(kernel, "context-worker");
    let (mailbox, created) =
        open_scripted_controller_with_meta(kernel, &started, &json!({"hostContext":{"version":1}}));
    let sid = created["result"]["sessionId"].as_str().unwrap();
    assert_runtime_state(kernel, &started["session_id"], "ready", None);
    assert_status(&mailbox, sid, "idle", None);
    assert_cohost_context_questions(&mailbox, kernel, &started, sid, rt, service);
    mailbox
        .send(SessionPayload::Closed {
            reason: "context controller disconnected".into(),
        })
        .unwrap();
    await_terminated_cohost_processes(kernel, &[&started["session_id"]]);
}

fn assert_cohost_context_questions(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    started: &Value,
    sid: &str,
    rt: &tokio::runtime::Runtime,
    service: &mock_anthropic_service::MockAnthropicService,
) {
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"context-mode","method":"session/setPermissionMode",
        "params":{"sessionId":sid,"permissionMode":"danger-full-access"}}),
    );
    let (mode, _) = until(mailbox, |message| message["id"] == "context-mode");
    assert!(mode.get("error").is_none(), "{mode}");
    let mut previous_request = None;
    for (index, context) in ["COHOST_CONTEXT_REVISION_A", "COHOST_CONTEXT_REVISION_B"]
        .into_iter()
        .enumerate()
    {
        let turn = format!("context-question-{index}");
        let answer = format!("COHOST_CONTEXT_ANSWER_{index}");
        let calls = json!([{"id":turn,"name":"AskUserQuestion",
            "input":{"questions":[{"id":"q1","prompt":format!("Question after cohost context refresh {index}")}]}}]);
        let before = rt.block_on(service.captured_requests()).len();
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":turn,"method":"session/prompt",
            "params":{"sessionId":sid,"prompt":[{"type":"text",
                "text":format!("PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{calls}")}]}}),
        );
        let (request, _) = until(mailbox, |message| {
            message["method"] == "_sudocode/session/host_context"
        });
        assert_eq!(request["params"]["sessionId"], sid);
        assert_runtime_state(kernel, &started["session_id"], "busy", None);
        assert_status(mailbox, sid, "running", None);
        assert_eq!(rt.block_on(service.captured_requests()).len(), before);
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":request["id"],
            "result":{"appendSystemPrompt":context}}),
        );
        let (question, _) = until(mailbox, |message| {
            message["method"] == "_scode/ask_user_question"
        });
        assert_eq!(question["params"]["sessionId"], sid);
        assert_runtime_state(
            kernel,
            &started["session_id"],
            "awaiting_input",
            Some("question"),
        );
        assert_status(mailbox, sid, "awaiting_input", Some("question"));
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":question["id"],
            "result":{"answers":[{"id":"q1","value":answer,"label":answer}]}}),
        );
        let (completed, _) = until(mailbox, |message| message["id"] == turn);
        assert_eq!(completed["result"]["stopReason"], "end_turn", "{completed}");
        let requests = rt.block_on(service.captured_requests());
        let last = requests
            .iter()
            .rev()
            .find(|request| !request.path.contains("count_tokens"))
            .unwrap();
        let body: Value = serde_json::from_str(&last.raw_body).unwrap();
        assert_cohost_context_prefix(&body, context, &mut previous_request);
        assert!(body["messages"].to_string().contains(&answer));
        if index == 1 {
            assert!(!body["system"]
                .to_string()
                .contains("COHOST_CONTEXT_REVISION_A"));
            assert!(body["messages"]
                .to_string()
                .contains("COHOST_CONTEXT_ANSWER_0"));
        }
        assert_runtime_state(kernel, &started["session_id"], "ready", None);
        assert_status(mailbox, sid, "idle", None);
    }
}

fn assert_cohost_context_prefix(
    body: &Value,
    context: &str,
    previous: &mut Option<(Value, Vec<Value>)>,
) {
    assert!(!body["system"].to_string().contains(context));
    assert!(body["messages"].to_string().contains(context));
    let mut messages = body["messages"].as_array().unwrap().clone();
    for message in &mut messages {
        if let Some(blocks) = message["content"].as_array_mut() {
            for block in blocks {
                if let Some(object) = block.as_object_mut() {
                    object.remove("cache_control");
                }
            }
        }
    }
    if let Some((system, prefix)) = previous {
        assert_eq!(&body["system"], system);
        assert!(messages.starts_with(prefix));
    }
    *previous = Some((body["system"].clone(), messages));
}

fn assert_cohost_permission_turns(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    started: &Value,
    fs: &KernelFsBackend<Kernel>,
    sid: &str,
) {
    for (turn, cancelled) in [("cancelled-turn", true), ("approved-turn", false)] {
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":turn,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"PARITY_SCENARIO:write_file_allowed"}]}}),
        );
        let (approval, _) = until(mailbox, |message| {
            message["method"] == "session/request_permission"
        });
        assert_eq!(approval["params"]["toolCall"]["title"], "write_file");
        assert!(
            fs.read_to_string("generated/output.txt").is_err(),
            "tool must wait for approval"
        );
        let state = call(
            kernel,
            "get_session_v1",
            &json!({"session_id":started["session_id"]}),
        );
        assert_eq!(state["state"], "awaiting_input");
        assert_runtime_state(
            kernel,
            &started["session_id"],
            "awaiting_input",
            Some("permission"),
        );
        assert_status(mailbox, sid, "awaiting_input", Some("permission"));
        let approval = recover_cohost_approval(mailbox, sid, &approval);
        if cancelled {
            send(
                mailbox,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
            );
        } else {
            let option = approval["params"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|option| option["kind"] == "allow_once")
                .unwrap()["optionId"]
                .clone();
            send(
                mailbox,
                json!({"jsonrpc":"2.0","id":approval["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}}),
            );
        }
        let (terminal, events) = until(mailbox, |message| message["id"] == turn);
        assert_runtime_state(kernel, &started["session_id"], "ready", None);
        assert_eq!(
            terminal["result"]["stopReason"],
            if cancelled { "cancelled" } else { "end_turn" },
            "{terminal}"
        );
        if cancelled {
            assert!(
                fs.read_to_string("generated/output.txt").is_err(),
                "cancelled tool must not run"
            );
        } else {
            assert!(
                events
                    .iter()
                    .any(|event| event["params"]["update"]["status"] == "completed"),
                "approved tool must complete: {events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|event| event.to_string().contains("write_file succeeded")),
                "tool output must stream through the mailbox: {events:?}"
            );
        }
    }
    assert_eq!(
        fs.read_to_string("generated/output.txt").unwrap(),
        "created by mock service\n"
    );
    let persisted = fs
        .read_to_string(&format!("/sessions/{sid}/transcript.jsonl"))
        .unwrap();
    assert!(persisted.contains("write_file succeeded"));
}

fn recover_cohost_approval(mailbox: &SessionMailbox<Kernel>, sid: &str, original: &Value) -> Value {
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"recover-approval","method":"_sudocode/session/recover","params":{"sessionId":sid}}),
    );
    let (recovered, seen) = until(mailbox, |message| message["id"] == "recover-approval");
    assert!(recovered.get("error").is_none(), "{recovered}");
    assert_eq!(
        recovered["result"]["current"]["interactions"]["pending"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(recovered["result"]["history"]["sessionId"], sid);
    let replay = seen
        .into_iter()
        .find(|message| message["method"] == "session/request_permission")
        .unwrap_or_else(|| {
            until(mailbox, |message| {
                message["method"] == "session/request_permission"
            })
            .0
        });
    assert_ne!(replay["id"], original["id"]);
    assert_eq!(replay["params"]["options"], original["params"]["options"]);
    // The replaced RPC can no longer reject the engine's still-live request.
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":original["id"],"result":{"outcome":{"outcome":"selected","optionId":"reject_once"}}}),
    );
    replay
}

fn subscribe_input_updates(mailbox: &SessionMailbox<Kernel>, sid: &str) {
    // This client consumes the input-delivery extension below. Ordinary ACP
    // prompts do not implicitly subscribe to that connection's notifications.
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"peer-input-subscription","method":"_sudocode/session/input",
            "params":{"sessionId":sid,"action":"snapshot"}}),
    );
    let (subscribed, _) = until(mailbox, |message| {
        message["id"] == "peer-input-subscription"
    });
    assert!(subscribed["result"]["state"].is_object(), "{subscribed}");
}

fn exercise_cohost_peer_input(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    fs: &KernelFsBackend<Kernel>,
    sid: &str,
) -> (String, Arc<runtime::mailbox::Mailbox>) {
    subscribe_input_updates(mailbox, sid);
    // A peer text message enters the same driver and asks the bound controller.
    let peer_path = a2a::conversation_transcript_path(&a2a::conversation_id("worker", "peer"));
    common::provision_stream_transcript(kernel, &peer_path);
    let peer_fs: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(kernel),
        &AgentDescriptor {
            pid: "pid-peer".to_string(),
            name: "peer".to_string(),
            owner_id: "test-owner".to_string(),
            zone_id: "root".to_string(),
            ..AgentDescriptor::default()
        },
        "/".to_string(),
    ));
    let peer = Arc::new(runtime::mailbox::Mailbox::daemon_absolute(
        peer_fs,
        "peer".into(),
    ));
    peer.sender()("worker", "PARITY_SCENARIO:write_file_denied").unwrap();
    let (approval, events) = until(mailbox, |message| {
        message["method"] == "session/request_permission"
    });
    assert!(
        events.iter().any(|event| {
            let update = &event["params"]["update"];
            update["sessionUpdate"] == "user_message_chunk"
                && update["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("<mailbox-message from=\"peer\">"))
        }),
        "a peer message reaches the session in the one wrapper every host uses: {events:?}"
    );
    let deny = approval["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["kind"] == "reject_once")
        .unwrap()["optionId"]
        .clone();
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":approval["id"],"result":{"outcome":{"outcome":"selected","optionId":deny}}}),
    );
    let (_, events) = until(mailbox, |message| {
        message
            .to_string()
            .contains("write_file denied as expected")
    });
    assert!(events
        .iter()
        .any(|event| event["params"]["update"]["status"] == "failed"));
    assert!(fs.read_to_string("generated/denied.txt").is_err());
    // A peer's message is one more input: its turn ends like any other, and the
    // session takes the next prompt only after that.
    until(mailbox, |message| {
        message["method"] == "_sudocode/session/input_update"
            && message["params"]["update"]["kind"] == "turn_complete"
    });
    (peer_path, peer)
}

fn assert_cohost_question_turns(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    started: &Value,
    sid: &str,
) {
    // Reverse questions and cancellation travel on the same channel as permissions.
    for (turn, cancelled) in [("cancel-question", true), ("answer-question", false)] {
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":turn,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"PARITY_SCENARIO:ask_user_question_roundtrip"}]}}),
        );
        // Prompt mode also approves the question tool before it asks the user.
        let (first, _) = until(mailbox, |m| {
            m["method"] == "session/request_permission" || m["method"] == "_scode/ask_user_question"
        });
        let question = if first["method"] == "session/request_permission" {
            let option = first["params"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["kind"] == "allow_once")
                .unwrap()["optionId"]
                .clone();
            send(
                mailbox,
                json!({"jsonrpc":"2.0","id":first["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}}),
            );
            until(mailbox, |m| m["method"] == "_scode/ask_user_question").0
        } else {
            first
        };
        assert_eq!(question["params"]["sessionId"], sid);
        assert_eq!(question["params"]["questions"][0]["id"], "q1");
        assert_runtime_state(
            kernel,
            &started["session_id"],
            "awaiting_input",
            Some("question"),
        );
        if cancelled {
            send(
                mailbox,
                json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
            );
        } else {
            send(
                mailbox,
                json!({"jsonrpc":"2.0","id":question["id"],"result":{"answers":[{"id":"q1","value":"blue","label":"Blue"}]}}),
            );
        }
        let (terminal, events) = until(mailbox, |m| m["id"] == turn);
        assert_eq!(
            terminal["result"]["stopReason"],
            if cancelled { "cancelled" } else { "end_turn" }
        );
        if !cancelled {
            assert!(
                events.iter().any(|e| e.to_string().contains("blue")),
                "{events:?}"
            );
        }
    }
}

fn assert_parallel_question_progress(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    started: &Value,
    fs: &KernelFsBackend<Kernel>,
    sid: &str,
) {
    // Waiting for a reverse question must not block a sibling tool's updates.
    // This exercises the same concurrent reply handling as the stdio ACP driver.
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"mode","method":"session/setPermissionMode",
        "params":{"sessionId":sid,"permissionMode":"danger-full-access"}}),
    );
    let (mode, _) = until(mailbox, |m| m["id"] == "mode");
    assert!(mode.get("error").is_none(), "{mode}");
    fs.write("parallel-read.txt", b"MAILBOX_PARALLEL_READ_RESULT")
        .unwrap();
    let calls = json!([
        {"id":"question", "name":"AskUserQuestion", "input":{"questions":[{"id":"q1","prompt":"MAILBOX_PARALLEL_QUESTION"}]}},
        {"id":"read", "name":"Read", "input":{"path":"parallel-read.txt"}}
    ]);
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"parallel","method":"session/prompt",
        "params":{"sessionId":sid,"prompt":[{"type":"text","text":format!("PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{calls}")}]}}),
    );
    let (question, events) = until(mailbox, |m| m["method"] == "_scode/ask_user_question");
    if !events
        .iter()
        .any(|m| m.to_string().contains("MAILBOX_PARALLEL_READ_RESULT"))
    {
        until(mailbox, |m| {
            m["method"] == "session/update"
                && m.to_string().contains("MAILBOX_PARALLEL_READ_RESULT")
        });
    }
    let state = call(
        kernel,
        "get_session_v1",
        &json!({"session_id":started["session_id"]}),
    );
    assert_eq!(
        state["state"], "awaiting_input",
        "question is still unanswered"
    );
    assert_runtime_state(
        kernel,
        &started["session_id"],
        "awaiting_input",
        Some("question"),
    );
    assert_status(mailbox, sid, "awaiting_input", Some("question"));
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":question["id"],
        "result":{"answers":[{"id":"q1","value":"ack","label":"ack"}]}}),
    );
    let (terminal, _) = until(mailbox, |m| m["id"] == "parallel");
    assert_eq!(terminal["result"]["stopReason"], "end_turn", "{terminal}");
}

// The isolated kernel cannot create a WAL. Dynamic workers choose their
// own IDs, so give each one a real framed stream when it creates its output,
// before the normal session writer opens it. Never replace a stream on an
// output update or retain the kernel through its own hook.
struct WorkerStreams {
    kernel: std::sync::Weak<Kernel>,
    root: String,
    provisioned: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl kernel::core::dispatch::NativeInterceptHook for WorkerStreams {
    fn name(&self) -> &'static str {
        "cohost-worker-streams"
    }

    fn mutating_path_suffixes(&self) -> &'static [&'static str] {
        &[".md"]
    }

    fn on_pre(
        &self,
        context: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        use kernel::core::dispatch::{HookContext, HookOutcome};
        if let HookContext::Write(write) = context {
            if let Some(stem) = write.path.strip_suffix(".md") {
                if stem
                    .rsplit_once('/')
                    .is_some_and(|(dir, _)| dir == self.root)
                    && self.provisioned.lock().unwrap().insert(stem.to_owned())
                {
                    self.kernel
                        .upgrade()
                        .ok_or("worker kernel dropped")?
                        .create_stream(&format!("{stem}.session.jsonl"), 1 << 20)
                        .map_err(|error| error.to_string())?;
                }
            }
        }
        Ok(HookOutcome::Pass)
    }
}

fn assert_child_controller_permissions(
    mailbox: &SessionMailbox<Kernel>,
    kernel: &Arc<Kernel>,
    started: &Value,
    fs: &KernelFsBackend<Kernel>,
    sid: &str,
    rt: &tokio::runtime::Runtime,
    service: &mock_anthropic_service::MockAnthropicService,
) {
    // A spawned worker retains Prompt mode and uses this controller for its
    // own file approval. Exercise a denial before an approval, using fresh
    // file contents and the actual child request rather than its canned reply.
    send(
        mailbox,
        json!({"jsonrpc":"2.0","id":"child-mode","method":"session/setPermissionMode",
        "params":{"sessionId":sid,"permissionMode":"prompt"}}),
    );
    let (mode, _) = until(mailbox, |m| m["id"] == "child-mode");
    assert!(mode.get("error").is_none(), "{mode}");
    let hook = kernel
        .enlist_hook_only_service("cohost-worker-streams")
        .unwrap();
    kernel.register_service_hook(
        &hook,
        Box::new(WorkerStreams {
            kernel: Arc::downgrade(kernel),
            root: fs.managed_root(runtime::ManagedRoot::SubAgents).unwrap(),
            provisioned: std::sync::Mutex::default(),
        }),
    );
    let child_path = mock_anthropic_service::SUBAGENT_CHILD_READ_PATH;
    for (turn, denied) in [("child-denied", true), ("child-approved", false)] {
        let nonce = format!(
            "CHILD_PERMISSION_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        fs.write(child_path, nonce.as_bytes()).unwrap();
        let first_request = rt.block_on(service.captured_requests()).len();
        send(
            mailbox,
            json!({"jsonrpc":"2.0","id":turn,"method":"session/prompt",
            "params":{"sessionId":sid,"prompt":[{"type":"text","text":
            "Delegate reading the child's notes. PARITY_SCENARIO:subagent_events_sync"}]}}),
        );
        let mut child_approvals = 0;
        loop {
            let (message, _) = until(mailbox, |message| {
                message["method"] == "session/request_permission" || message["id"] == turn
            });
            if message["id"] == turn {
                assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
                break;
            }
            let input: Value =
                serde_json::from_str(message["params"]["toolCall"]["rawInput"].as_str().unwrap())
                    .unwrap();
            let child_read = input["path"] == child_path;
            assert!(
                child_read || input["prompt"].is_string(),
                "unexpected approval: {message}"
            );
            if child_read {
                child_approvals += 1;
                let state = call(
                    kernel,
                    "get_session_v1",
                    &json!({"session_id":started["session_id"]}),
                );
                assert_eq!(state["state"], "awaiting_input", "{state}");
                let requests = rt.block_on(service.captured_requests());
                assert!(
                    requests[first_request..]
                        .iter()
                        .all(|request| !request.raw_body.contains(&nonce)),
                    "the child read its file before approval"
                );
            }
            send(
                mailbox,
                json!({"jsonrpc":"2.0","id":message["id"],
                "result":{"outcome":{"outcome":"selected","optionId":
                if child_read && denied { "reject_once" } else { "allow_once" }}}}),
            );
        }
        let requests = rt.block_on(service.captured_requests());
        assert_eq!(
            child_approvals, 1,
            "child approval never reached the controller; turn={turn}, requests={}, storage refused={}",
            requests.len() - first_request,
            requests[first_request..].iter().any(|request| request
                .raw_body
                .contains("shared_session_requires_atomic_append_storage"))
        );
        assert_child_approval_results(&requests, first_request, &nonce, denied);
    }
}

fn assert_child_approval_results(
    requests: &[mock_anthropic_service::CapturedRequest],
    first_request: usize,
    nonce: &str,
    denied: bool,
) {
    let results: Vec<Value> = requests[first_request..]
        .iter()
        .map(|request| serde_json::from_str::<Value>(&request.raw_body).unwrap())
        .filter(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"].as_array().unwrap().iter().any(|block| {
                            block["type"] == "text"
                                && block["text"]
                                    .as_str()
                                    .unwrap()
                                    .contains("PARITY_SCENARIO:subagent_tool_child")
                        })
                })
        })
        .flat_map(|request| request["messages"].as_array().unwrap().clone())
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert!(
        !results.is_empty(),
        "no child tool result reached the model"
    );
    assert!(
        results
            .iter()
            .all(|result| result["is_error"].as_bool().unwrap_or(false) == denied),
        "child approval was not honored: {results:?}"
    );
    assert_eq!(
        results
            .iter()
            .any(|result| result.to_string().contains(nonce)),
        !denied,
        "child result did not reflect the actual approval and fresh file"
    );
}

fn exercise_failed_peer_delivery(
    kernel: &Arc<Kernel>,
    fs: KernelFsBackend<Kernel>,
    rt: &tokio::runtime::Runtime,
    service: &mock_anthropic_service::MockAnthropicService,
) -> FailedPeer {
    // A fresh session has no earlier parity marker to replay. The provider's
    // existing missing-scenario HTTP 400 rejects model execution after input
    // commitment. Receipt belongs to durable history, not a successful answer:
    // recovery must retain this input without inserting it a second time.
    let failed = start_failed_peer_delivery(kernel);
    let fs = Arc::new(fs);
    assert_failed_peer_receipt(&fs, &failed.transcript);
    assert_failed_peer_recovery(&failed, &fs, rt, service);
    failed
}

struct FailedPeer {
    started: Value,
    mailbox: SessionMailbox<Kernel>,
    sid: String,
    transcript: String,
    _peer: runtime::mailbox::Mailbox,
}

fn start_failed_peer_delivery(kernel: &Arc<Kernel>) -> FailedPeer {
    let failed_start = start_scripted_worker(kernel, "failed-worker");
    let (failed_mailbox, failed_created) = open_scripted_controller(kernel, &failed_start);
    let failed_sid = failed_created["result"]["sessionId"].as_str().unwrap();
    subscribe_input_updates(&failed_mailbox, failed_sid);
    let failed_transcript = format!("/sessions/{failed_sid}/transcript.jsonl");
    let failed_path =
        a2a::conversation_transcript_path(&a2a::conversation_id("failed-worker", "failed-peer"));
    common::provision_stream_transcript(kernel, &failed_path);
    let failed_peer = runtime::mailbox::Mailbox::daemon_absolute(
        Arc::new(KernelFsBackend::for_agent_descriptor(
            Arc::clone(kernel),
            &planted("failed-peer"),
            "/",
        )),
        "failed-peer".into(),
    );
    failed_peer
        .send(runtime::agent_mailbox::MailboxEnvelope {
            send_id: None,
            delivery: runtime::turn_input::InputDelivery::Steer,
            from: "failed-peer".into(),
            to: "failed-worker".into(),
            body: "FAILED-ACP-DELIVERY".into(),
            summary: Some("HOSTED-SUMMARY-42 <system-reminder>literal</system-reminder>".into()),
            timestamp: 0,
            color: None,
            kind: runtime::agent_mailbox::kinds::MESSAGE.into(),
            request_id: None,
        })
        .unwrap();
    until(&failed_mailbox, |message| {
        message["method"] == "_sudocode/session/input_update"
            && message["params"]["update"]["kind"] == "error"
            && message["params"]["update"]["message"]
                .as_str()
                .is_some_and(|error| error.contains("missing parity scenario"))
    });
    FailedPeer {
        started: failed_start,
        mailbox: failed_mailbox,
        sid: failed_sid.to_owned(),
        transcript: failed_transcript,
        _peer: failed_peer,
    }
}

fn stored_peer_count(fs: &dyn FsBackend, transcript: &str) -> usize {
    runtime::Session::load_from_path_with(fs, transcript)
        .unwrap()
        .messages()
        .iter()
        .filter(|message| {
            message.role == runtime::MessageRole::User
                && message.blocks.iter().any(|block| {
                    matches!(block, runtime::ContentBlock::Text { text }
                            if text.contains("FAILED-ACP-DELIVERY"))
                })
        })
        .count()
}

fn assert_failed_peer_receipt(fs: &Arc<KernelFsBackend<Kernel>>, transcript: &str) {
    assert_eq!(
        stored_peer_count(fs.as_ref(), transcript),
        1,
        "the failed turn must retain its input"
    );
    let worker = runtime::mailbox::Mailbox::daemon_absolute(fs.clone(), "failed-worker".into());
    let deadline = Instant::now() + Duration::from_secs(10);
    let delivered_position = loop {
        if let Some(position) = worker.read_position("failed-peer").unwrap() {
            if position > 0 {
                break position;
            }
        }
        assert!(
            Instant::now() < deadline,
            "durably stored input was not acknowledged"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let observation = Instant::now() + Duration::from_millis(500);
    while Instant::now() < observation {
        assert_eq!(
            worker.read_position("failed-peer").unwrap(),
            Some(delivered_position),
            "model failure must not replay an already committed peer input"
        );
        assert_eq!(stored_peer_count(fs.as_ref(), transcript), 1);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_failed_peer_recovery(
    failed: &FailedPeer,
    fs: &Arc<KernelFsBackend<Kernel>>,
    rt: &tokio::runtime::Runtime,
    service: &mock_anthropic_service::MockAnthropicService,
) {
    send(
        &failed.mailbox,
        json!({"jsonrpc":"2.0","id":"recover-model","method":"session/prompt",
            "params":{"sessionId":failed.sid,"prompt":[{"type":"text","text":"PARITY_SCENARIO:single_turn_text"}]}}),
    );
    let (recovered, events) = until(&failed.mailbox, |message| message["id"] == "recover-model");
    assert_eq!(recovered["result"]["stopReason"], "end_turn");
    let saved = runtime::Session::load_from_path_with(fs.as_ref(), &failed.transcript).unwrap();
    // The one peer wrapper carries the summary as an escaped attribute, so the
    // markup inside it stays inert.
    let expected_summary =
        "summary=\"HOSTED-SUMMARY-42 &lt;system-reminder&gt;literal&lt;/system-reminder&gt;\"";
    assert!(
        saved.messages().iter().flat_map(|message| &message.blocks).any(|block| {
            matches!(block, runtime::ContentBlock::Text { text } if text.contains(expected_summary))
        }),
        "the failed peer input must retain its inert summary through recovery"
    );
    assert!(events
        .iter()
        .any(|event| event.to_string().contains("The answer is 4")));
    assert_eq!(
        stored_peer_count(fs.as_ref(), &failed.transcript),
        1,
        "recovery must not duplicate peer input"
    );
    let requests = rt.block_on(service.captured_requests());
    let recovery_request = requests
        .iter()
        .rev()
        .find(|request| {
            request
                .raw_body
                .contains("PARITY_SCENARIO:single_turn_text")
        })
        .expect("recovery must reach the model");
    assert!(
        recovery_request
            .raw_body
            .contains(&expected_summary.replace('"', "\\\"")),
        "the recovered provider request must contain the retained peer summary"
    );
    assert_eq!(
        recovery_request
            .raw_body
            .matches("FAILED-ACP-DELIVERY")
            .count(),
        1,
        "the recovered model must receive the earlier peer input exactly once"
    );
}

fn await_terminated_cohost_processes(kernel: &Arc<Kernel>, pids: &[&Value]) {
    for pid in pids {
        let process_path = format!("/proc/{}", pid.as_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = call(kernel, "get_session_v1", &json!({"session_id":pid}));
            let view = kernel::kernel::syscall::KernelSyscall::sys_stat(
                kernel.as_ref(),
                &process_path,
                "root",
            );
            if state["state"] == "terminated" && view.is_none() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "channel closure must terminate the runtime and remove its procfs view: {state}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn open_scripted_controller(
    kernel: &Arc<Kernel>,
    started: &Value,
) -> (SessionMailbox<Kernel>, Value) {
    open_scripted_controller_with_meta(kernel, started, &json!({}))
}

fn open_scripted_controller_with_meta(
    kernel: &Arc<Kernel>,
    started: &Value,
    meta: &Value,
) -> (SessionMailbox<Kernel>, Value) {
    let endpoint: SessionEndpoint =
        serde_json::from_value(started["session_endpoint"].clone()).unwrap();
    let ctx = OperationContext::new("test-owner", "root", false, Some("operator"), false);
    let mailbox =
        SessionMailbox::open(Arc::clone(kernel), ctx, endpoint, SessionSide::Controller).unwrap();
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    );
    let (initialized, _) = until(&mailbox, |message| message["id"] == "init");
    assert_eq!(
        initialized["result"]["_meta"]["sudocode"]["runtimeStatus"]["version"], 1,
        "{initialized}"
    );
    assert_eq!(
        initialized["result"]["_meta"]["sudocode"]["hostContext"]["version"], 1,
        "{initialized}"
    );
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"new","method":"session/new",
            "params":{"cwd":"/","mcpServers":[],"_meta":{"sudocode":meta}}}),
    );
    let (created, _) = until(&mailbox, |message| message["id"] == "new");
    assert!(created.get("error").is_none(), "{created}");
    let sid = created["result"]["sessionId"].as_str().unwrap();
    assert_eq!(started["durable_session_id"], sid);
    assert_eq!(
        created["result"]["_meta"]["sudocode"]["workspace"]["fileRoot"],
        format!(
            "/proc/{}/workspace",
            started["session_id"].as_str().unwrap()
        )
    );
    assert!(
        created["result"]["_meta"]["sudocode"]["workspace"]["shellRoot"]
            .as_str()
            .unwrap()
            .contains("worker")
    );
    (mailbox, created)
}
