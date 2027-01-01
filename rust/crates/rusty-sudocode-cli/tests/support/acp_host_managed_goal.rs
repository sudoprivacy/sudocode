//! Exercise the private host protocol on real, separately configured ACP
//! processes. Only the model endpoint is a fixture.
use super::{acp_pty::Host, fixture, Capture, TestEnv, WAIT};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FLAG: &str = "SUDOCODE_EXPERIMENT_HOST_MANAGED_GOAL";
const GOAL: &str = "_sudocode/session/goal";
const TASKS: &str = "_sudocode/session/tasks";
const PROMPT: &str = "session/prompt";

fn capabilities() -> Value {
    json!({"_meta":{"sudocode":{"tasks":{"version":1},"hostManagedGoal":{"version":1}}}})
}

fn workspace(env: &TestEnv) -> Value {
    json!({"cwd":env.workspace_root().canonicalize().unwrap(), "mcpServers":[],
        "_meta":{"sudocode":{"memory":"disabled"}}})
}

fn connect(env: &TestEnv) -> Host {
    let mut host = Host::spawn(env, false, &[(FLAG, "1")]);
    let init = host.request(
        "initialize",
        &json!({"protocolVersion":1,"clientCapabilities":capabilities()}),
    );
    assert_eq!(
        init["_meta"]["sudocode"],
        capabilities()["_meta"]["sudocode"]
    );
    host
}

fn binding() -> Value {
    json!({"tenant_id":"tenant","user_id":"user","session_instance_id":"session",
        "binding_id":"binding","storage_id":"storage"})
}

fn action(host: &Host, action: &str, id: &str, rev: u64) -> Value {
    json!({"sessionId":host.session, "action":action, "operation_id":id, "binding":binding(),
        "writer_epoch":1,"expected_native_revision":rev})
}

fn observe(host: &mut Host) -> Value {
    host.request(
        TASKS,
        &json!({"sessionId":host.session, "binding":binding()}),
    )["snapshot"]
        .clone()
}

fn bound(env: &TestEnv, capture: &Capture) -> Host {
    let _ = fixture(env, capture);
    bind(env)
}

fn bind(env: &TestEnv) -> Host {
    let mut host = connect(env);
    host.session = host.request("session/new", &workspace(env))["sessionId"]
        .as_str()
        .unwrap()
        .into();
    let mut bind = action(&host, "bind", "initial", 0);
    bind["spec"] = json!({"objective":"HOST_OBJECTIVE"});
    let initial = host.request(GOAL, &bind);
    assert_eq!(initial["snapshot"]["goal"]["status"], "paused");
    assert_eq!(initial["snapshot"]["native_revision"], 1);
    assert_eq!(host.request(GOAL, &bind), initial);
    bind["spec"]["objective"] = json!("changed");
    rejected(&mut host, GOAL, &bind);
    host
}

fn execution(n: u64) -> Value {
    json!({"dispatch_id":format!("dispatch-{n}"), "run_id":"run","prompt_seq":n,
        "grant_id":format!("grant-{n}"),"writer_epoch":1})
}

fn prompt(host: &mut Host, capture: &Capture, n: u64, text: &str) -> Value {
    let snapshot = observe(host);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    json!({"sessionId":host.session, "prompt":[{"type":"text","text":text}],
        "_meta":{"sudocode":{"hostManagedGoal":{"binding":binding(),"writer_epoch":1,
        "expected_native_revision":snapshot["native_revision"],"goal_id":snapshot["goal"]["id"],
        "execution":execution(n),"not_after_ms":now+90_000,
        "prompt_sha256":format!("{:x}",Sha256::digest(text.as_bytes())),
        "egress_url":format!("{}/v1/messages",capture.url)}}}})
}

fn receipt(host: &mut Host, verb: &str, n: u64) -> Value {
    let mut op = action(host, verb, &format!("{verb}-{n}"), 1);
    op["execution"] = execution(n);
    host.request(GOAL, &op)["snapshot"]["dispatch"].clone()
}

#[track_caller]
fn rejected(host: &mut Host, method: &str, params: &Value) {
    let reply = host.response(method, params);
    assert!(
        reply["error"].is_object(),
        "{method} unexpectedly succeeded: {reply}"
    );
}

#[test]
fn ordinary_and_private_hosts_cannot_promote_each_other() {
    let ordinary = TestEnv::new_mock("host-goal-ordinary");
    let model = Capture::new();
    let _ = fixture(&ordinary, &model);
    let mut plain =
        Host::with_client_capabilities(&ordinary, false, &[(FLAG, "0")], &capabilities());
    let bind = action(&plain, "bind", "no", 0);
    rejected(&mut plain, GOAL, &bind);
    plain.close();

    let env = TestEnv::new_mock("host-goal-negotiation");
    let mut legacy = Host::spawn(&env, false, &[(FLAG, "1")]);
    rejected(
        &mut legacy,
        "initialize",
        &json!({"protocolVersion":1,"clientCapabilities":{}}),
    );
    let mut private = connect(&env);
    rejected(
        &mut private,
        "session/new",
        &json!({"cwd":env.workspace_root(),"mcpServers":[]}),
    );
    let mut outside = workspace(&env);
    outside["cwd"] = json!(ordinary.workspace_root().canonicalize().unwrap());
    rejected(&mut private, "session/new", &outside);
    assert_eq!(model.bodies().len(), 0);
}

#[test]
fn private_goal_connection_never_acquires_peer_authority() {
    let env = TestEnv::new_mock("host-goal-no-peer");
    let capture = Capture::new();
    let _ = fixture(&env, &capture);
    let flags = [(FLAG, "1"), ("SUDOCODE_EXPERIMENT_VFS_PEER_STREAMS", "1")];
    let mut host = Host::spawn(&env, false, &flags);
    let mut mixed = capabilities();
    mixed["_meta"]["sudocode"]["peerInput"] = json!({
        "version":3,"ackEncoding":engine_acp::peer_offer::ACK_ENCODING_VERSION
    });
    let init = host.request(
        "initialize",
        &json!({"protocolVersion":1,"clientCapabilities":mixed}),
    );
    assert_eq!(
        init["_meta"]["sudocode"],
        capabilities()["_meta"]["sudocode"]
    );
    let mut probe = workspace(&env);
    probe["_meta"]["sudocode"]["nodeBinding"] = json!({"version":1});
    rejected(&mut host, "session/new", &probe);
    let created = host.request("session/new", &workspace(&env));
    host.session = created["sessionId"].as_str().unwrap().into();
    for key in ["nodeBinding", "peer"] {
        assert!(created["_meta"]["sudocode"].get(key).is_none());
    }
    let sid = &host.session;
    let directory = json!({"sessionId":sid});
    let send = json!({"sessionId":sid,"to":"peer:other","message":"no peer","summary":"blocked"});
    let offer = json!({"sessionId":sid,"threadId":"private","maxBytes":8192});
    for (method, params) in [
        ("_sudocode/a2a/agent_list", directory),
        ("_sudocode/a2a/send", send),
        ("_sudocode/session/peer_offer", offer),
    ] {
        let reply = host.response(method, &params);
        assert_eq!(reply["error"]["code"], -32602, "{method}: {reply}");
        let denied = "private goal session requires host authorization";
        assert_eq!(reply["error"]["data"], denied, "{method}: {reply}");
    }
    host.close();
    assert_eq!(capture.bodies().len(), 0);
}

#[test]
fn one_claim_one_turn_and_model_completion_needs_human_review() {
    let env = TestEnv::new_mock("host-goal-one-shot");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let mut query = json!({"sessionId":host.session,"binding":binding()});
    query["binding"]["tenant_id"] = json!("foreign");
    rejected(&mut host, TASKS, &query);
    let raw = json!({"sessionId":host.session,"prompt":[{"type":"text","text":"ordinary"}]});
    rejected(&mut host, PROMPT, &raw);
    let request = prompt(&mut host, &capture, 1, "SAVE_PARENT_LIST");
    let mut unsupported = request.clone();
    unsupported["_meta"]["sudocode"]["expectedContext"] = json!({
        "sessionId":"other","revision":999,"digest":"other","lastTraceId":"other"
    });
    rejected(&mut host, PROMPT, &unsupported);
    let slash = prompt(&mut host, &capture, 1, "/goal clear");
    rejected(&mut host, PROMPT, &slash);
    let unbound = json!({"sessionId":host.session,"action":"snapshot"});
    rejected(&mut host, "_sudocode/session/input", &unbound);
    for (field, value) in [
        ("writer_epoch", json!(2)),
        ("expected_native_revision", json!(0)),
        ("not_after_ms", json!(1)),
        ("prompt_sha256", json!("invalid")),
    ] {
        let mut invalid = request.clone();
        invalid["_meta"]["sudocode"]["hostManagedGoal"][field] = value;
        rejected(&mut host, PROMPT, &invalid);
    }
    assert_eq!(capture.bodies().len(), 0);
    assert_eq!(host.request(PROMPT, &request)["stopReason"], "end_turn");
    let done = observe(&mut host);
    assert_eq!(done["native_revision"], 2);
    assert_eq!(done["goal"]["usage"]["turns"], 1);
    assert_eq!(done["dispatch"]["status"], "completed");
    assert_eq!(done["dispatch"]["attempts"], 2);
    assert_eq!(done["todos"][0]["content"], "PARENT_ONLY", "{done}");
    assert_eq!(capture.bodies().len(), 2);
    assert!(capture.bodies()[0]["messages"]
        .to_string()
        .contains("HOST_OBJECTIVE"));
    let complete = prompt(
        &mut host,
        &capture,
        2,
        "Automatic goal continuation. GOAL_WIRE_CHECK",
    );
    rejected(&mut host, PROMPT, &complete);
    assert_eq!(receipt(&mut host, "ackReceipt", 1)["acknowledged"], true);
    let mut replay = prompt(&mut host, &capture, 1, "SAVE_PARENT_LIST");
    rejected(&mut host, PROMPT, &replay);
    replay["_meta"]["sudocode"]["hostManagedGoal"]["execution"]["dispatch_id"] = json!("alias");
    rejected(&mut host, PROMPT, &replay);
    assert_eq!(host.request(PROMPT, &complete)["stopReason"], "end_turn");
    let final_state = observe(&mut host);
    assert_eq!(final_state["goal"]["status"], "paused");
    assert_eq!(final_state["goal"]["reason"], "awaiting_review");
    receipt(&mut host, "ackReceipt", 2);
    let extra = prompt(&mut host, &capture, 3, "Should not be sent.");
    rejected(&mut host, PROMPT, &extra);
    let achieve = action(&host, "achieve", "approved", 3);
    assert_eq!(
        host.request(GOAL, &achieve)["snapshot"]["goal"]["status"],
        "complete"
    );
    let invalid = action(&host, "pause", "wrong-reopen", 4);
    rejected(&mut host, GOAL, &invalid);
    let reopen = action(&host, "reopen", "reopened", 4);
    assert_eq!(
        host.request(GOAL, &reopen)["snapshot"]["goal"]["status"],
        "paused"
    );
    assert_eq!(capture.bodies().len(), 4);
    host.close();
}

#[test]
fn cancellation_before_delivery_and_receipts_survive_rebinding() {
    let env = TestEnv::new_mock("host-goal-reconnect");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let sid = host.session.clone();
    let request = prompt(&mut host, &capture, 1, "Do this exactly once.");
    assert_eq!(
        receipt(&mut host, "cancelDispatch", 1)["status"],
        "cancelled"
    );
    assert_eq!(receipt(&mut host, "ackReceipt", 1)["attempts"], 0);
    rejected(&mut host, PROMPT, &request);
    let accepted = prompt(&mut host, &capture, 2, "Do this exactly once.");
    host.request(PROMPT, &accepted);
    let done = observe(&mut host);
    host.close();
    drop(host);

    let mut resumed = connect(&env);
    let mut load = workspace(&env);
    load["sessionId"] = json!(sid);
    resumed.request("session/load", &load);
    resumed.session = sid;
    assert_eq!(observe(&mut resumed), done);
    let cancelled = resumed.request(
        TASKS,
        &json!({"sessionId":resumed.session,
        "binding":binding(),"dispatch_id":"dispatch-1"}),
    );
    assert_eq!(cancelled["snapshot"]["dispatch"]["acknowledged"], true);
    assert_eq!(cancelled["snapshot"]["dispatch"]["status"], "cancelled");
    let initial = resumed.request(
        TASKS,
        &json!({"sessionId":resumed.session,
        "binding":binding(),"operation_id":"initial"}),
    );
    assert_eq!(initial["snapshot"]["native_revision"], 1);
    assert_eq!(observe(&mut resumed), done);
    let mut rebind = action(&resumed, "bind", "rebind", 2);
    rejected(&mut resumed, GOAL, &rebind);
    rebind["writer_epoch"] = json!(2);
    let recovery = resumed.request(GOAL, &rebind);
    let handoff = &recovery["snapshot"];
    assert_eq!(handoff["native_revision"], 3);
    assert_eq!(handoff["recovery_only"], true);
    assert_eq!(handoff["goal"]["id"], done["goal"]["id"]);
    assert_eq!(handoff["dispatch"], done["dispatch"]);
    assert!(handoff.get("task").is_none());
    assert_eq!(observe(&mut resumed)["task"], done["task"]);
    rejected(&mut resumed, PROMPT, &accepted);
    let mut ack = action(&resumed, "ackReceipt", "after-rebind", 2);
    ack["execution"] = execution(2);
    ack["writer_epoch"] = json!(2);
    resumed.request(GOAL, &ack);
    assert_eq!(resumed.request(GOAL, &rebind), recovery);
    assert!(observe(&mut resumed)["dispatch"].is_null());
    assert_eq!(capture.bodies().len(), 1);

    let path = task_path(&env, &resumed);
    std::fs::remove_file(&path).unwrap();
    let query = json!({"sessionId":resumed.session,"binding":binding()});
    rejected(&mut resumed, TASKS, &query);
    rejected(&mut resumed, GOAL, &rebind);
    drop(resumed);
    let mut lost = connect(&env);
    rejected(&mut lost, "session/load", &load);
    assert!(!path.exists());
    assert_eq!(capture.bodies().len(), 1);
}

fn task_path(env: &TestEnv, host: &Host) -> std::path::PathBuf {
    let root = env.workspace_root().canonicalize().unwrap();
    let sessions = root
        .join(".scode/sessions")
        .join(runtime::session_control::workspace_fingerprint(&root));
    runtime::session_control::session_transcript_path(&sessions, &host.session)
        .with_extension("tasks.json")
}

#[test]
fn cold_load_rejects_corrupt_goal_even_when_the_json_still_parses() {
    let env = TestEnv::new_mock("host-goal-corrupt");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let path = task_path(&env, &host);
    let mut load = workspace(&env);
    load["sessionId"] = json!(host.session);
    host.close();
    drop(host);

    let saved = std::fs::read_to_string(&path).unwrap();
    let altered = saved.replacen("HOST_OBJECTIVE", "HOST_OBJECTIVF", 1);
    assert_ne!(saved, altered);
    for bytes in ["{", &altered] {
        std::fs::write(&path, bytes).unwrap();
        rejected(&mut connect(&env), "session/load", &load);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
    }
    assert_eq!(capture.bodies().len(), 0);
}

#[test]
fn a_restored_snapshot_cannot_satisfy_the_hosts_newer_revision() {
    let env = TestEnv::new_mock("host-goal-rollback");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let path = task_path(&env, &host);
    let mut load = workspace(&env);
    load["sessionId"] = json!(host.session);
    let saved = std::fs::read(&path).unwrap();
    let pause = action(&host, "pause", "paused", 1);
    assert_eq!(host.request(GOAL, &pause)["snapshot"]["native_revision"], 2);
    std::fs::write(&path, &saved).unwrap();
    let query = json!({"sessionId":host.session,"binding":binding()});
    rejected(&mut host, TASKS, &query);
    drop(host);

    let mut restored = connect(&env);
    restored.request("session/load", &load);
    restored.session = load["sessionId"].as_str().unwrap().into();
    assert_eq!(observe(&mut restored)["native_revision"], 1);
    let mut takeover = action(&restored, "bind", "reopen", 2);
    takeover["writer_epoch"] = json!(2);
    rejected(&mut restored, GOAL, &takeover);
    assert_eq!(std::fs::read(path).unwrap(), saved);
    assert_eq!(capture.bodies().len(), 0);
}

#[test]
fn a_second_process_cannot_take_over_a_live_writer() {
    let env = TestEnv::new_mock("host-goal-writers");
    let capture = Capture::new();
    let mut writer = bound(&env, &capture);
    let mut load = workspace(&env);
    load["sessionId"] = json!(writer.session);
    let mut peer = connect(&env);
    let blocked = peer.response("session/load", &load);
    assert!(
        blocked["error"]["data"]
            .as_str()
            .is_some_and(|s| s.contains("session_writer_busy")),
        "{blocked}"
    );
    let request = prompt(&mut writer, &capture, 1, "Only once.");
    rejected(&mut peer, PROMPT, &request);
    assert_eq!(capture.bodies().len(), 0);
    assert_eq!(writer.request(PROMPT, &request)["stopReason"], "end_turn");
    peer.session.clone_from(&writer.session);
    writer.close();
    drop(writer);

    peer.request("session/load", &load);
    let mut takeover = action(&peer, "bind", "reopen", 2);
    takeover["writer_epoch"] = json!(2);
    assert_eq!(peer.request(GOAL, &takeover)["snapshot"]["writer_epoch"], 2);
    rejected(&mut peer, PROMPT, &request);
    assert_eq!(capture.bodies().len(), 1);
}

#[test]
fn pause_and_proposal_decisions_are_bound_to_the_current_revision() {
    let env = TestEnv::new_mock("host-goal-decision");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let pause = action(&host, "pause", "pause", 1);
    host.request(GOAL, &pause);
    let blocked = prompt(&mut host, &capture, 1, "Should not be sent.");
    rejected(&mut host, PROMPT, &blocked);
    let resume = action(&host, "resume", "resume", 2);
    host.request(GOAL, &resume);
    assert_eq!(capture.bodies().len(), 0);
    let request = prompt(
        &mut host,
        &capture,
        1,
        "Automatic goal continuation. GOAL_INITIAL_FACT",
    );
    host.request(PROMPT, &request);
    receipt(&mut host, "ackReceipt", 1);
    let pending = observe(&mut host);
    assert_eq!(pending["proposed"]["objective"], "GOAL_CORRECTED_FACT");
    assert_eq!(pending["task"]["objective"], "HOST_OBJECTIVE");
    let mut decide = action(&host, "resolveProposal", "approve", 4);
    decide["accept"] = json!(true);
    decide["proposal_id"] = pending["goal"]["id"].clone();
    rejected(&mut host, GOAL, &decide);
    decide["proposal_id"] = pending["proposal_id"].clone();
    let accepted = host.request(GOAL, &decide);
    assert_eq!(
        accepted["snapshot"]["task"]["objective"],
        "GOAL_CORRECTED_FACT"
    );
    let clear = action(&host, "clear", "clear", 5);
    host.request(GOAL, &clear);
    assert_eq!(host.request(GOAL, &decide), accepted);
    assert!(observe(&mut host)["goal"].is_null());
    let seal = action(&host, "seal", "seal", 6);
    assert_eq!(host.request(GOAL, &seal)["snapshot"]["sealed"], true);
    let mut replace = action(&host, "replace", "after-seal", 7);
    replace["spec"] = json!({"objective":"Closed"});
    rejected(&mut host, GOAL, &replace);
    assert_eq!(capture.bodies().len(), 2);
    host.close();
}

fn hold(host: &mut Host, capture: &Capture, request: &Value) -> (u64, std::sync::mpsc::Sender<()>) {
    let (release, gate) = std::sync::mpsc::channel();
    *capture.held_response.lock().unwrap() = Some(gate);
    let pending = host.send_request(PROMPT, request);
    let start = Instant::now();
    while capture.bodies().is_empty() {
        assert!(start.elapsed() < WAIT, "missing authorized request");
        std::thread::sleep(Duration::from_millis(25));
    }
    (pending, release)
}

#[test]
fn only_the_matching_dispatch_can_cancel_a_running_turn() {
    let env = TestEnv::new_mock("host-goal-cancel");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let request = prompt(&mut host, &capture, 1, "Do this exactly once.");
    let (pending, release) = hold(&mut host, &capture, &request);
    let mut wrong = action(&host, "cancelDispatch", "wrong", 0);
    wrong["execution"] = execution(1);
    wrong["execution"]["grant_id"] = json!("wrong");
    rejected(&mut host, GOAL, &wrong);
    assert_eq!(observe(&mut host)["dispatch"]["status"], "running");
    assert_eq!(
        receipt(&mut host, "cancelDispatch", 1)["status"],
        "cancelling"
    );
    release.send(()).unwrap();
    let completed = host.receive(pending);
    let status = observe(&mut host);
    // If the provider request was dropped before a response was observed,
    // only host reconciliation may resolve this cancellation.
    if completed["error"].is_object() {
        assert_eq!(status["dispatch"]["status"], "cancelling", "{completed}");
        assert!(status["dispatch"]["attempts"].is_null());
    } else {
        assert_eq!(completed["result"]["stopReason"], "cancelled");
        assert_eq!(status["dispatch"]["status"], "cancelled");
        assert_eq!(status["dispatch"]["attempts"], 1);
    }
    assert_eq!(capture.bodies().len(), 1);
}

#[test]
fn disconnected_in_flight_claim_cannot_be_reissued() {
    let env = TestEnv::new_mock("host-goal-disconnect");
    let capture = Capture::new();
    let mut host = bound(&env, &capture);
    let request = prompt(&mut host, &capture, 1, "Do this exactly once.");
    let (_, release) = hold(&mut host, &capture, &request);
    let mut load = workspace(&env);
    load["sessionId"] = json!(host.session);
    assert_eq!(observe(&mut host)["dispatch"]["status"], "running");
    drop(host);
    release.send(()).unwrap();
    let mut resumed = connect(&env);
    resumed.request("session/load", &load);
    resumed.session = load["sessionId"].as_str().unwrap().into();
    let mut rebind = action(&resumed, "bind", "rebind", 1);
    rebind["writer_epoch"] = json!(2);
    resumed.request(GOAL, &rebind);
    let mut fresh = prompt(&mut resumed, &capture, 2, "Do this exactly once.");
    let claim = &mut fresh["_meta"]["sudocode"]["hostManagedGoal"];
    claim["writer_epoch"] = json!(2);
    claim["execution"]["writer_epoch"] = json!(2);
    rejected(&mut resumed, PROMPT, &fresh);
    let frozen = observe(&mut resumed);
    assert_eq!(frozen["dispatch"]["status"], "running");
    assert!(frozen["dispatch"]["attempts"].is_null());
    assert_eq!(capture.bodies().len(), 1);
}

/// A clean HTTP EOF can still be an incomplete model stream. Omit one
/// part at a time so the same positive case exercises the actual decoder.
pub(super) fn chat_response(request: &Value) -> String {
    let scenario = request["messages"].to_string();
    let mut body = String::new();
    let mut send = |choices: Value, usage: Value| {
        let frame = json!({"id":"host-reply","model":"managed-chat-fixture","choices":choices,"usage":usage});
        write!(body, "data: {frame}\n\n").unwrap();
    };
    send(
        json!([{"index":0,"delta":{"role":"assistant","content":"partial answer"}}]),
        Value::Null,
    );
    if scenario.contains("TEXT_ONLY") {
        return body;
    }
    if !scenario.contains("NO_REASON") {
        send(
            json!([{"index":0,"delta":{},"finish_reason":"stop"}]),
            Value::Null,
        );
    }
    if !scenario.contains("NO_USAGE") {
        let mut usage = json!({"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"prompt_tokens_details":{"cached_tokens":0}});
        if scenario.contains("PARTIAL_USAGE") {
            usage.as_object_mut().unwrap().remove("completion_tokens");
        }
        send(json!([]), usage);
    }
    if !scenario.contains("NO_DONE") {
        body.push_str("data: [DONE]\n\n");
    }
    body
}

#[test]
fn managed_chat_needs_a_real_stop_usage_and_stream_terminator() {
    for case in [
        "COMPLETE",
        "TEXT_ONLY",
        "NO_REASON",
        "NO_USAGE",
        "PARTIAL_USAGE",
        "NO_DONE",
    ] {
        let env = TestEnv::new_mock("managed-chat");
        let capture = Capture::new();
        let _ = fixture(&env, &capture);
        let path = env.config_home().join("sudocode.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["auth_modes"]["api-key"]["openai"] =
            json!({"baseUrl":format!("{}/v1",capture.url),"apiKey":"test-pty-key"});
        config["models"]["claude-sonnet"]["providers"]["api-key"] =
            json!({"provider":"openai","api":"openai-completions","model":"managed-chat-fixture"});
        std::fs::write(path, config.to_string()).unwrap();
        let mut host = bind(&env);
        let mut request = prompt(&mut host, &capture, 1, case);
        request["_meta"]["sudocode"]["hostManagedGoal"]["egress_url"] =
            json!(format!("{}/v1/chat/completions", capture.url));
        let reply = host.response(PROMPT, &request);
        let snapshot = observe(&mut host);
        let dispatch = &snapshot["dispatch"];
        assert_eq!(capture.bodies().len(), 1, "{case}: {reply}");
        if case == "COMPLETE" {
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
            assert_eq!(dispatch["status"], "completed");
            assert_eq!(dispatch["attempts"], 1);
        } else {
            assert!(reply["error"].is_object(), "{case}: {reply}");
            assert_eq!(dispatch["status"], "running", "{case}: {snapshot}");
            assert!(dispatch["attempts"].is_null());
            rejected(&mut host, PROMPT, &request);
            assert_eq!(capture.bodies().len(), 1);
        }
        host.close();
    }
}
