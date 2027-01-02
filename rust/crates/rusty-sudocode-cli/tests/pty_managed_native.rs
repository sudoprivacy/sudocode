//! Native CLI through authenticated `ManagedAgentService` and the common ACP handler.
//! Run all managed journeys through run-managed-subprocess.sh on an isolated node.
mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use common::session_controller::{self, Controller};
use common::TestEnv;
use nexus_vfs_client::NexusVfsClient;
use serde_json::{json, Value};
use std::sync::Arc;

struct Lines {
    incoming: Arc<Controller>,
    requests: VecDeque<Value>,
}

type ControlWriter = Arc<Controller>;

#[cfg(unix)]
#[test]
fn managed_resource_scope_observes_actual_descendant_cpu_memory_and_exit() {
    let env = TestEnv::new_mock("managed-resource-scope");
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../e2e/terminal-resize/resource-scope-acceptance.cjs");
    let node = std::env::var_os("SCODE_TERMINAL_HOST").unwrap_or_else(|| "node".into());
    let mut terminal = env.spawn_binary_with_env(
        Path::new(&node),
        &[script.to_str().unwrap()],
        &[("ELECTRON_RUN_AS_NODE", "1")],
    );
    terminal.expect("MANAGED RESOURCE TREE OK").unwrap();
    assert_eq!(terminal.expect_eof().unwrap(), 0);
}

fn wait_file(path: &Path) {
    let deadline = Instant::now() + common::DEFAULT_TIMEOUT;
    while !path.is_file() {
        assert!(Instant::now() < deadline, "missing {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn publish_fixture(path: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    use std::io::Write;

    // Consumers wait for the final name. Creating it before writing would
    // publish an empty or partial prompt, session ID or response.
    let path = path.as_ref();
    let mut pending = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    pending.write_all(content.as_ref()).unwrap();
    pending.persist(path).unwrap();
}

fn fixture_name() -> String {
    module_path!().split_once("::").map_or_else(
        || "native_host_fixture".into(),
        |(_, module)| format!("{module}::native_host_fixture"),
    )
}

fn expect_question(env: &TestEnv, terminal: &pty_expect::PtySession, header: &str) {
    common::expect_screen(
        terminal,
        |screen| common::input_and_footer_of(screen).is_some_and(|area| area.contains(header)),
        env.timeout(),
        header,
    );
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn native_cli_keeps_terminal_input_while_acp_controls_the_same_session() {
    journey("close");
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_revocation_restores_the_native_terminal_and_exits() {
    journey("disconnect");
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn native_session_switches_keep_the_control_address_and_update_durable_identity() {
    journey("switch");
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_cancel_stops_a_native_turn_without_closing_its_terminal() {
    journey("cancel");
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn managed_revocation_during_an_active_turn_restores_the_terminal_and_exits() {
    journey("disconnect-active");
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn dual_question_answers_resolve_both_surfaces_and_ignore_late_or_invalid_replies() {
    question_journey(false);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn late_acp_initialization_receives_the_current_terminal_question() {
    question_journey(true);
}

fn question_journey(late: bool) {
    let env = TestEnv::new_mock("managed-dual-question");
    let name = fixture_name();
    let binary = common::scode_bin();
    let mut terminal = env.spawn_binary_with_env(
        &std::env::current_exe().unwrap(),
        &["--exact", &name, "--ignored", "--nocapture"],
        &[
            ("SCODE_NATIVE_FIXTURE_BIN", binary.to_str().unwrap()),
            (
                "SCODE_NATIVE_FIXTURE_END",
                if late { "questions-late" } else { "questions" },
            ),
        ],
    );
    common::expect_input_line_cleared(&terminal, env.timeout(), "native input ready");
    // Wait for actual service admission, but leave ACP uninitialized in the
    // late-client case until the terminal is already showing the request.
    wait_file(&env.workspace_root().join(if late {
        "native-admitted"
    } else {
        "native-control-ready"
    }));
    let single = env.prompt("", "ask_user_question_two_fields");
    let multi = env.tool_batch_prompt(&json!([{"id":"managed-multi", "name":"AskUserQuestion", "input":{"questions":[
        {"id":"fruit","prompt":"Pick two fruits?","kind":"multi_select","allowCustomInput":false,
         "options":[{"label":"apple","value":"apple"},{"label":"pear","value":"pear"},{"label":"plum","value":"plum"}]}
    ]}}]));
    for round in 0..5 {
        let (prompt, header) = if round < 3 {
            (&single, "1/2  Pick a fruit?")
        } else {
            (&multi, "1/1  Pick two fruits?")
        };
        let marker = common::turn_status_marker(&terminal);
        terminal.send(&format!("{prompt}\r")).unwrap();
        expect_question(&env, &terminal, header);
        std::fs::write(
            env.workspace_root()
                .join(format!("native-question-visible-{round}")),
            "ready",
        )
        .unwrap();
        wait_file(
            &env.workspace_root()
                .join(format!("native-question-client-{round}")),
        );
        if round == 4 {
            expect_question(&env, &terminal, header);
            terminal.send("12").unwrap();
            expect_question(&env, &terminal, "[Submit] (2 chosen)");
            terminal.send("\x1b[B\x1b[B").unwrap();
            expect_question(&env, &terminal, "> [Submit] (2 chosen)");
            terminal.send("\r").unwrap();
        } else if matches!(round, 1 | 2) {
            // The late answer from round 0 and malformed round-2 payload must
            // leave this actual terminal question available to its human.
            expect_question(&env, &terminal, header);
            terminal.send("2").unwrap();
            expect_question(&env, &terminal, "2/2  Pick a size?");
            terminal.send("1").unwrap();
        }
        common::expect_turn_complete_after(
            &terminal,
            &marker,
            env.timeout(),
            "first valid answer completes the actual tool",
        );
        common::expect_input_line_cleared(
            &terminal,
            env.timeout(),
            "both-field question dismissed",
        );
        wait_file(
            &env.workspace_root()
                .join(format!("native-question-done-{round}")),
        );
        assert_question_result(&env, round);
    }
    finish_native_fixture(&env, &mut terminal);
}

fn assert_question_result(env: &TestEnv, round: usize) {
    let requests = env.captured_message_bodies();
    let last: Value = serde_json::from_str(requests.last().unwrap()).unwrap();
    let result = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find_map(|message| {
            message["content"].as_array()?.iter().find_map(|block| {
                (block["type"] == "tool_result"
                    && block["tool_use_id"]
                        == if round < 3 {
                            "toolu_ask_user_question_two_fields"
                        } else {
                            "managed-multi"
                        })
                .then(|| block["content"].clone())
            })
        })
        .expect("the provider receives the actual question result");
    let (fruit, size) = if round == 0 {
        ("plum", "large")
    } else {
        ("pear", "small")
    };
    let text = match &result {
        Value::String(text) => text.as_str(),
        Value::Array(blocks) => blocks[0]["text"].as_str().unwrap(),
        other => panic!("unexpected question result: {other}"),
    };
    let answers: Value = serde_json::from_str(text).unwrap();
    let values: Vec<_> = answers["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|answer| {
            (
                answer["id"].as_str().unwrap(),
                answer["value"].as_str().unwrap(),
            )
        })
        .collect();
    let expected = match round {
        3 => [("fruit", "pear"), ("fruit", "plum")],
        4 => [("fruit", "apple"), ("fruit", "pear")],
        _ => [("fruit", fruit), ("size", size)],
    };
    assert_eq!(
        values, expected,
        "only the first valid answer reaches round {round}: {result}"
    );
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn terminal_and_acp_prompts_share_the_running_session_and_next_turn_queue() {
    input_queue_journey(None);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn a_native_model_change_precedes_queued_terminal_and_acp_inputs() {
    input_queue_journey(Some("mock-switched-model"));
}

fn assert_shared_requests(env: &TestEnv, next_model: Option<&str>) {
    let bodies = env.captured_message_bodies();
    let last: Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
    if let Some(model) = next_model {
        for body in &bodies {
            let body: Value = serde_json::from_str(body).unwrap();
            let messages = body["messages"].to_string();
            if messages.contains("ACP_QUEUED") || messages.contains("LOCAL_QUEUED") {
                assert_eq!(
                    body["model"], model,
                    "every queued request uses the selected model"
                );
            } else {
                assert_ne!(
                    body["model"], model,
                    "active turn retains its original model"
                );
            }
            assert!(
                !messages.contains("/model "),
                "local settings never reach the model"
            );
        }
    }
    let history = last["messages"].to_string();
    assert_eq!(history.matches("ACP_QUEUED").count(), 1, "{history}");
    assert_eq!(history.matches("LOCAL_QUEUED").count(), 1, "{history}");
}

fn input_queue_journey(next_model: Option<&str>) {
    let env = TestEnv::new_mock("managed-dual-input");
    if let Some(model) = next_model {
        let path = env.config_home().join("sudocode.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["models"][model] = json!({
            "alias":model, "name":"Switched model fixture", "input":["text"],
            "providers":{"api-key":{"provider":"anthropic","model":model}}
        });
        std::fs::write(path, config.to_string()).unwrap();
    }
    let name = fixture_name();
    let binary = common::scode_bin();
    let mut terminal = env.spawn_binary_with_env(
        &std::env::current_exe().unwrap(),
        &["--exact", &name, "--ignored", "--nocapture"],
        &[
            ("SCODE_NATIVE_FIXTURE_BIN", binary.to_str().unwrap()),
            ("SCODE_NATIVE_FIXTURE_END", "inputs"),
        ],
    );
    wait_file(&env.workspace_root().join("native-control-ready"));
    let first =
        common::terminal_host::prose_prompt(&env, "FIRST_NATIVE_TURN", json!({"delay_ms":1}));
    terminal.send(&format!("{first}\r")).unwrap();
    wait_file(&env.workspace_root().join("prose-ready"));
    if let Some(model) = next_model {
        terminal.send(&format!("/model {model}\r")).unwrap();
        common::expect_screen(
            &terminal,
            |screen| screen.contains(&format!("Model switches to {model} after this turn.")),
            env.timeout(),
            "native settings reserve the next shared turn without blocking input",
        );
    }
    let nonce = format!("SHARED_WORKSPACE_{}", std::process::id());
    std::fs::write(env.workspace_root().join("fixture.txt"), &nonce).unwrap();
    let remote = env.prompt("ACP_QUEUED read fixture.txt", "read_file_roundtrip");
    publish_fixture(env.workspace_root().join("native-remote-prompt"), &remote);
    common::expect_screen(
        &terminal,
        |_| env.workspace_root().join("native-remote-pending").is_file(),
        env.timeout(),
        "ACP prompt admitted while the terminal turn is active",
    );
    let local = env.prompt("LOCAL_QUEUED read fixture.txt", "read_file_roundtrip");
    terminal.send(&format!("{local}\t")).unwrap();
    common::expect_screen(
        &terminal,
        |screen| screen.contains("queued:") && screen.contains("LOCAL_QUEUED"),
        env.timeout(),
        "terminal and ACP share a queued-input projection",
    );
    assert_eq!(
        env.captured_message_count(),
        1,
        "queued prompts cannot start a concurrent model turn"
    );
    assert!(
        !env.workspace_root().join("native-remote-result").exists(),
        "ACP must not complete with another input's turn"
    );
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    wait_file(&env.workspace_root().join("native-remote-result"));
    common::expect_screen(
        &terminal,
        |screen| screen.contains(&nonce),
        env.timeout(),
        "ACP's actual file tool renders into the same terminal",
    );
    assert_shared_requests(&env, next_model);
    common::expect_input_line_cleared(&terminal, env.timeout(), "shared turn finished");
    assert_live_input_history(&mut terminal, next_model, env.timeout());
    terminal
        .send("\x15")
        .expect("clear recalled draft without submitting it");
    finish_native_fixture(&env, &mut terminal);
    let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .expect("shared session must persist after managed close");
    let restored = runtime::Session::load_from_path(path).unwrap();
    let prompts: Vec<String> = restored
        .prompt_history
        .into_iter()
        .map(|entry| entry.text)
        .collect();
    assert_eq!(
        prompts,
        [first, remote, local],
        "resume history must retain each frontend's accepted input once, in admission order"
    );
}

fn assert_live_input_history(
    terminal: &mut pty_expect::PtySession,
    next_model: Option<&str>,
    timeout: Duration,
) {
    // Local slash commands belong to editor recall, while only admitted
    // prompts enter the engine's persisted prompt history below.
    let model_command = next_model.map(|model| format!("/model {model}"));
    for marker in [
        Some("LOCAL_QUEUED"),
        Some("ACP_QUEUED"),
        model_command.as_deref(),
        Some("PROSE_CONTROL"),
    ]
    .into_iter()
    .flatten()
    {
        terminal.send("\x1b[A").expect("recall accepted input");
        common::expect_screen(
            terminal,
            |screen| common::input_line_of(screen).contains(marker),
            timeout,
            &format!("live history must recall {marker} exactly once in admission order"),
        );
    }
}

async fn input_client(cwd: &Path, sid: &str, writer: &ControlWriter, lines: &mut Lines) {
    wait_client_file(&cwd.join("native-remote-prompt")).await;
    let prompt = std::fs::read_to_string(cwd.join("native-remote-prompt")).unwrap();
    write_message(
        writer,
        json!({"jsonrpc":"2.0", "id":40, "method":"session/prompt", "params":{"sessionId":sid,"prompt":[{"type":"text","text":prompt}]}}),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = request(
            writer,
            lines,
            41,
            "_sudocode/session/input",
            json!({"sessionId":sid,"action":"snapshot"}),
        )
        .await;
        assert!(state.get("result").is_some(), "{state}");
        if state["result"]["state"]["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|input| {
                input["display"]
                    .as_str()
                    .is_some_and(|display| display.contains("ACP_QUEUED"))
            })
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "remote prompt was not admitted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(cwd.join("native-remote-pending"), "pending").unwrap();
    loop {
        let result = message(lines).await;
        if result["id"] == 40 {
            assert!(result.get("result").is_some(), "{result}");
            publish_fixture(cwd.join("native-remote-result"), result.to_string());
            break;
        }
        assert!(
            result.get("id").is_none(),
            "unexpected interactive request: {result}"
        );
    }
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn native_input_notifications_require_the_clients_explicit_wire_subscription() {
    subscription_journey(false);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn subscribed_input_updates_skip_unchanged_projections() {
    subscription_journey(true);
}

fn subscription_journey(subscribed: bool) {
    let env = TestEnv::new_mock("managed-input-subscription");
    let binary = common::scode_bin();
    let mut terminal = env.spawn_binary_with_env(
        &std::env::current_exe().unwrap(),
        &["--exact", &fixture_name(), "--ignored", "--nocapture"],
        &[
            ("SCODE_NATIVE_FIXTURE_BIN", binary.to_str().unwrap()),
            (
                "SCODE_NATIVE_FIXTURE_END",
                if subscribed {
                    "subscription-projection"
                } else {
                    "subscription"
                },
            ),
        ],
    );
    wait_file(&env.workspace_root().join("native-control-ready"));
    wait_file(&env.workspace_root().join("subscription-ready"));
    for phase in if subscribed { 2..3 } else { 0..3 } {
        let prompt = common::terminal_host::prose_prompt(
            &env,
            &format!("SUBSCRIPTION_REPLY_{phase}"),
            json!({"delay_ms":1}),
        );
        let marker = common::turn_status_marker(&terminal);
        publish_fixture(
            env.workspace_root()
                .join(format!("subscription-prompt-{phase}")),
            &prompt,
        );
        if phase != 1 {
            terminal.send(&format!("{prompt}\r")).unwrap();
        }
        wait_file(&env.workspace_root().join("prose-ready"));
        std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
        common::expect_turn_complete_after(
            &terminal,
            &marker,
            env.timeout(),
            "subscription turn finished",
        );
        common::expect_input_line_cleared(&terminal, env.timeout(), "subscription terminal ready");
        std::fs::write(
            env.workspace_root()
                .join(format!("subscription-finished-{phase}")),
            "finished",
        )
        .unwrap();
        let report = env
            .workspace_root()
            .join(format!("subscription-observed-{phase}.json"));
        wait_file(&report);
        assert_subscription_report(
            &serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap(),
            phase,
        );
        wait_file(
            &env.workspace_root()
                .join(format!("subscription-verified-{phase}")),
        );
        std::fs::remove_file(env.workspace_root().join("prose-ready")).unwrap();
        std::fs::remove_file(env.workspace_root().join("prose-release")).unwrap();
    }
    assert_eq!(
        env.captured_message_count(),
        if subscribed { 1 } else { 3 },
        "subscription must not start a model turn"
    );
    finish_native_fixture(&env, &mut terminal);
}

fn assert_subscription_report(report: &Value, phase: usize) {
    assert!(
        report["chunks"].as_u64().unwrap() > 0,
        "ordinary ACP output must remain available in phase {phase}: {report}"
    );
    let updates = report["updates"].as_array().unwrap();
    if phase < 2 {
        assert!(
            updates.is_empty(),
            "legacy client received unsolicited input notifications in phase {phase}: {updates:?}"
        );
        return;
    }
    for kind in ["state", "committed", "turn_complete"] {
        assert!(
            updates.iter().any(|update| update["kind"] == kind),
            "subscribed client missed {kind}: {report}"
        );
    }
    let mut previous = None;
    let mut revision = 0;
    for update in updates.iter().filter(|update| update["kind"] == "state") {
        let mut state = update["state"].clone();
        let next_revision = state
            .as_object_mut()
            .unwrap()
            .remove("revision")
            .unwrap()
            .as_u64()
            .unwrap();
        assert!(
            next_revision > revision,
            "wire revisions must advance: {report}"
        );
        assert!(
            previous.as_ref() != Some(&state),
            "subscribed client received unchanged projection: {report}"
        );
        previous = Some(state);
        revision = next_revision;
    }
}

async fn subscribe_input_client(sid: &str, writer: &ControlWriter, lines: &mut Lines) {
    let snapshot = request(
        writer,
        lines,
        42,
        "_sudocode/session/input",
        json!({"sessionId":sid,"action":"snapshot"}),
    )
    .await;
    assert_eq!(snapshot["result"]["state"]["running"], false, "{snapshot}");
    // A normal ACP operation must retain the explicit subscription.
    let list = request(writer, lines, 43, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);
}

async fn subscription_client(
    cwd: &Path,
    sid: &str,
    writer: &ControlWriter,
    lines: &mut Lines,
    subscribed: bool,
) {
    if subscribed {
        subscribe_input_client(sid, writer, lines).await;
    }
    std::fs::write(cwd.join("subscription-ready"), "ready").unwrap();
    for phase in if subscribed { 2..3 } else { 0..3 } {
        wait_client_file(&cwd.join(format!("subscription-prompt-{phase}"))).await;
        if phase == 1 {
            let prompt = std::fs::read_to_string(cwd.join("subscription-prompt-1")).unwrap();
            write_message(
                writer,
                json!({"jsonrpc":"2.0","id":40,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":prompt}]}}),
            );
        }
        wait_client_file(&cwd.join(format!("subscription-finished-{phase}"))).await;
        // A command through the engine is a causal barrier after the terminal
        // turn, so absence is proved without a timing-based quiet period.
        write_message(
            writer,
            json!({"jsonrpc":"2.0","id":41,"method":"_sudocode/session/status","params":{"sessionId":sid}}),
        );
        let mut chunks = 0;
        let mut updates = Vec::new();
        let mut prompt_replied = phase != 1;
        let mut status_replied = false;
        loop {
            let value = message(lines).await;
            if value["id"] == 40 {
                assert!(value.get("result").is_some(), "{value}");
                prompt_replied = true;
            } else if value["id"] == 41 {
                assert!(value.get("result").is_some(), "{value}");
                status_replied = true;
            } else if value["method"] == "_sudocode/session/input_update" {
                updates.push(value["params"]["update"].clone());
            } else if value["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                chunks += 1;
            } else {
                assert!(value.get("id").is_none(), "unexpected request: {value}");
            }
            if status_replied && prompt_replied {
                break;
            }
        }
        publish_fixture(
            cwd.join(format!("subscription-observed-{phase}.json")),
            serde_json::to_vec(&json!({"chunks":chunks,"updates":updates})).unwrap(),
        );
        if phase == 1 {
            subscribe_input_client(sid, writer, lines).await;
        }
        std::fs::write(
            cwd.join(format!("subscription-verified-{phase}")),
            "verified",
        )
        .unwrap();
    }
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn first_valid_permission_answer_controls_actual_shell_side_effects() {
    permission_journey(false);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn late_acp_initialization_can_approve_the_current_terminal_tool() {
    permission_journey(true);
}

fn permission_journey(late: bool) {
    let env = TestEnv::new_mock("managed-dual-permission");
    let name = fixture_name();
    let binary = common::scode_bin();
    let mut terminal = env.spawn_binary_with_env(
        &std::env::current_exe().unwrap(),
        &["--exact", &name, "--ignored", "--nocapture"],
        &[
            ("SCODE_NATIVE_FIXTURE_BIN", binary.to_str().unwrap()),
            (
                "SCODE_NATIVE_FIXTURE_END",
                if late {
                    "permissions-late"
                } else {
                    "permissions"
                },
            ),
        ],
    );
    common::expect_input_line_cleared(&terminal, env.timeout(), "native input ready");
    // Wait for actual service admission, but leave ACP uninitialized in the
    // late-client case until the terminal is already showing the request.
    wait_file(&env.workspace_root().join(if late {
        "native-admitted"
    } else {
        "native-control-ready"
    }));
    for round in 0..4 {
        let prompt = format!(
            "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}",
            json!([{
                "id": format!("approval-{round}"), "name":"Bash", "input":{"command":"echo granted >> permission-effects.txt"}
            }])
        );
        let marker = common::turn_status_marker(&terminal);
        terminal.send(&format!("{prompt}\r")).unwrap();
        common::expect_screen(
            &terminal,
            |screen| screen.contains("Allow this tool call?"),
            env.timeout(),
            "both frontends see the actual shell permission",
        );
        std::fs::write(
            env.workspace_root()
                .join(format!("native-permission-visible-{round}")),
            "ready",
        )
        .unwrap();
        wait_file(
            &env.workspace_root()
                .join(format!("native-permission-client-{round}")),
        );
        if round != 0 {
            common::expect_screen(
                &terminal,
                |screen| screen.contains("Allow this tool call?"),
                env.timeout(),
                "invalid and stale ACP answers do not approve a tool",
            );
            terminal.send(if round == 3 { "1" } else { "2" }).unwrap();
        }
        common::expect_turn_complete_after(
            &terminal,
            &marker,
            env.timeout(),
            "permission decision reaches the runtime",
        );
        wait_file(
            &env.workspace_root()
                .join(format!("native-permission-done-{round}")),
        );
        let effects =
            std::fs::read_to_string(env.workspace_root().join("permission-effects.txt")).unwrap();
        assert_eq!(
            effects.lines().count(),
            if round == 3 { 2 } else { 1 },
            "only the winning valid approval can launch the actual shell: {effects}"
        );
    }
    assert_changed_permission_policy(&env, &mut terminal);
    finish_native_fixture(&env, &mut terminal);
}

fn assert_changed_permission_policy(env: &TestEnv, terminal: &mut pty_expect::PtySession) {
    terminal.send("/permissions read-only\r").unwrap();
    common::expect_screen(
        terminal,
        |screen| {
            common::input_and_footer_of(screen)
                .is_some_and(|footer| footer.contains("⏵⏵ read-only"))
        },
        env.timeout(),
        "permission footer follows the engine's current policy",
    );
    let denied = env.tool_batch_prompt(&json!([{
        "id":"read-only-blocked", "name":"Bash",
        "input":{"command":"echo forbidden >> permission-effects.txt"}
    }]));
    let marker = common::turn_status_marker(terminal);
    terminal.send(&format!("{denied}\r")).unwrap();
    common::expect_turn_complete_after(
        terminal,
        &marker,
        env.timeout(),
        "updated permission policy applied",
    );
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("permission-effects.txt")).unwrap(),
        "granted\ngranted\n",
        "the displayed read-only policy must refuse the real shell write",
    );
}

async fn permission_client(cwd: &Path, writer: &ControlWriter, lines: &mut Lines) {
    let mut old_id = Value::Null;
    for round in 0..4 {
        let request = loop {
            let message = message(lines).await;
            if message.get("id").is_some() && message["method"] == "session/request_permission" {
                break message;
            }
        };
        wait_client_file(&cwd.join(format!("native-permission-visible-{round}"))).await;
        let request = if round == 0 {
            let recovered = recover_interaction(writer, lines, &request).await;
            write_message(
                writer,
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":{"outcome":"selected","optionId":"reject_once"}}}),
            );
            recovered
        } else {
            request
        };
        let id = request["id"].clone();
        let response = |id: Value, option: &str| json!({"jsonrpc":"2.0", "id":id, "result":{"outcome":{"outcome":"selected","optionId":option}}});
        match round {
            0 => {
                old_id = id.clone();
                write_message(writer, response(id.clone(), "allow_once"));
            }
            1 => write_message(writer, response(old_id.clone(), "allow_once")),
            2 => write_message(writer, response(id.clone(), "allow_imposter")),
            _ => {}
        }
        std::fs::write(
            cwd.join(format!("native-permission-client-{round}")),
            "sent",
        )
        .unwrap();
        if matches!(round, 1 | 3) {
            loop {
                let notice = message(lines).await;
                if notice["method"] == "$/cancel_request" {
                    assert_eq!(notice["params"]["requestId"], id);
                    break;
                }
            }
            // A competing answer to this same request arrives after terminal
            // resolution. It must neither reverse nor repeat the shell effect.
            write_message(
                writer,
                response(
                    id,
                    if round == 1 {
                        "allow_once"
                    } else {
                        "reject_once"
                    },
                ),
            );
        }
        std::fs::write(cwd.join(format!("native-permission-done-{round}")), "done").unwrap();
    }
}

async fn wait_client_file(path: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !path.is_file() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "missing {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn write_message(writer: &ControlWriter, message: Value) {
    writer.send_raw(message);
}

async fn recover_interaction(writer: &ControlWriter, lines: &mut Lines, original: &Value) -> Value {
    write_message(
        writer,
        json!({"jsonrpc":"2.0","id":"recover-pending","method":"_sudocode/session/recover","params":{"sessionId":writer.session_id()}}),
    );
    let mut replay = None;
    let mut cancelled = false;
    let mut recovered = false;
    while replay.is_none() || !cancelled || !recovered {
        let response = message(lines).await;
        if response["id"] == "recover-pending" {
            assert!(
                response.get("error").is_none(),
                "history must be readable while the engine awaits approval: {response}"
            );
            assert_eq!(
                response["result"]["current"]["interactions"]["pending"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                response["result"]["history"]["sessionId"],
                writer.session_id()
            );
            recovered = true;
        } else if response["method"] == "$/cancel_request" {
            assert_eq!(response["params"]["requestId"], original["id"]);
            cancelled = true;
        } else if response["method"] == original["method"] {
            assert_ne!(
                response["id"], original["id"],
                "a lost client request gets a new RPC identity"
            );
            replay = Some(response);
        }
    }
    replay.unwrap()
}

async fn question_client(cwd: &Path, writer: &ControlWriter, lines: &mut Lines) {
    let mut old_id = Value::Null;
    for round in 0..5 {
        let request = loop {
            let message = message(lines).await;
            if message.get("id").is_some() && message["method"] == "_scode/ask_user_question" {
                break message;
            }
        };
        wait_client_file(&cwd.join(format!("native-question-visible-{round}"))).await;
        let request = if round == 0 {
            let recovered = recover_interaction(writer, lines, &request).await;
            write_message(
                writer,
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"answers":[{"id":"fruit","value":"STALE_ANSWER"}]}}),
            );
            recovered
        } else {
            request
        };
        let id = request["id"].clone();
        if round == 0 {
            old_id = id.clone();
            write_message(
                writer,
                json!({"jsonrpc":"2.0", "id":id, "result":{"answers":[{"id":"fruit","value":"plum"},{"id":"size","value":"large"}]}}),
            );
        } else if round == 1 {
            write_message(
                writer,
                json!({"jsonrpc":"2.0", "id":old_id, "result":{"answers":[{"id":"fruit","value":"STALE_ANSWER"}]}}),
            );
        } else if round >= 3 {
            let second = if round == 3 {
                "plum"
            } else {
                "not-a-declared-choice"
            };
            write_message(
                writer,
                json!({"jsonrpc":"2.0","id":id,"result":{"answers":[
                    {"id":"fruit","value":"pear"}, {"id":"fruit","value":second}
                ]}}),
            );
        } else {
            write_message(
                writer,
                json!({"jsonrpc":"2.0", "id":id, "result":{"invalid":"not an answer"}}),
            );
        }
        std::fs::write(cwd.join(format!("native-question-client-{round}")), "sent").unwrap();
        if round == 1 {
            loop {
                let notice = message(lines).await;
                if notice["method"] == "$/cancel_request" {
                    assert_eq!(
                        notice["params"]["requestId"], id,
                        "dismiss the exact ACP question answered in the terminal"
                    );
                    break;
                }
            }
            write_message(
                writer,
                json!({"jsonrpc":"2.0", "id":id, "result":{"answers":[{"id":"fruit","value":"apple"},{"id":"size","value":"large"}]}}),
            );
        }
        std::fs::write(cwd.join(format!("native-question-done-{round}")), "done").unwrap();
    }
}

fn journey(ending: &str) {
    let env = TestEnv::new_mock("managed-native-cli");
    let name = fixture_name();
    let binary = common::scode_bin();
    let mut terminal = env.spawn_binary_with_env(
        &std::env::current_exe().unwrap(),
        &["--exact", &name, "--ignored", "--nocapture"],
        &[
            ("SCODE_NATIVE_FIXTURE_BIN", binary.to_str().unwrap()),
            ("SCODE_NATIVE_FIXTURE_END", ending),
        ],
    );
    common::expect_screen(
        &terminal,
        |screen| screen.contains('❯'),
        common::DEFAULT_TIMEOUT,
        "native CLI prompt",
    );
    wait_file(&env.workspace_root().join("native-control-ready"));
    // Startup/control polling must not start a model turn.
    assert_eq!(env.captured_message_count(), 0);
    let prompt = common::terminal_host::prose_prompt(
        &env,
        "NativeManagedReply 中文 🎉",
        json!({"delay_ms":1}),
    );
    let marker = common::turn_status_marker(&terminal);
    terminal.send(&format!("{prompt}\r")).unwrap();
    wait_file(&env.workspace_root().join("prose-ready"));
    std::fs::write(env.workspace_root().join("native-observe-busy"), "observe").unwrap();
    wait_file(&env.workspace_root().join("native-busy-observed"));
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    common::expect_screen(
        &terminal,
        |screen| screen.contains("NativeManagedReply"),
        common::DEFAULT_TIMEOUT,
        "native model output",
    );
    common::expect_turn_complete_after(
        &terminal,
        &marker,
        common::DEFAULT_TIMEOUT,
        "native turn completed",
    );
    assert_eq!(env.captured_message_count(), 1);
    if matches!(ending, "cancel" | "disconnect-active") {
        std::fs::remove_file(env.workspace_root().join("prose-ready")).unwrap();
        std::fs::remove_file(env.workspace_root().join("prose-release")).unwrap();
        let gated = common::terminal_host::prose_prompt(
            &env,
            "Cancel this open stream",
            json!({"delay_ms": 1}),
        );
        terminal.send(&format!("{gated}\r")).unwrap();
        wait_file(&env.workspace_root().join("prose-ready"));
        if ending == "cancel" {
            std::fs::write(env.workspace_root().join("native-cancel-request"), "cancel").unwrap();
            wait_file(&env.workspace_root().join("native-cancelled"));
        }
        assert_eq!(env.captured_message_count(), 2);
        if ending == "cancel" {
            assert_turn_after_cancel(&env, &mut terminal);
        }
    }
    if ending == "switch" {
        assert_native_transcript_changes(&env, &mut terminal);
    }
    terminal.send("native-draft").unwrap();
    common::expect_input_line(
        &terminal,
        "native-draft",
        common::DEFAULT_TIMEOUT,
        "terminal retains input ownership",
    );
    terminal.resize(30, 75).unwrap();
    common::expect_input_line(
        &terminal,
        "native-draft",
        common::DEFAULT_TIMEOUT,
        "resize preserves native input",
    );
    finish_native_fixture(&env, &mut terminal);
    assert_native_teardown(&env, ending);

    if ending == "close" {
        assert_direct_provider_prefix(&env, &prompt);
    }
}

fn assert_turn_after_cancel(env: &TestEnv, terminal: &mut pty_expect::PtySession) {
    // Leave the cancelled producer gated. Only the next turn can
    // deliver this reply, using the same engine and terminal.
    let next = common::terminal_host::prose_prompt(
        env,
        "NativeAfterCancel",
        json!({"ready": null, "release": null, "delay_ms": 1}),
    );
    let before = common::turn_status_marker(terminal);
    terminal.send(&format!("{next}\r")).unwrap();
    common::expect_screen(
        terminal,
        |screen| screen.contains("NativeAfterCancel"),
        env.timeout(),
        "a fresh terminal turn survives ACP cancellation",
    );
    common::expect_turn_complete_after(
        terminal,
        &before,
        env.timeout(),
        "the fresh turn completed",
    );
    assert_eq!(env.captured_message_count(), 3);
}

fn finish_native_fixture(env: &TestEnv, terminal: &mut pty_expect::PtySession) {
    std::fs::write(env.workspace_root().join("native-control-finish"), "finish").unwrap();
    let status = terminal.expect_eof().unwrap();
    assert_eq!(
        status,
        0,
        "native host failed:\n{}\nreceipt: {:?}",
        terminal.render(common::screen_contents),
        std::fs::read_to_string(env.workspace_root().join("native-control-receipt.json"))
    );
}

fn assert_native_teardown(env: &TestEnv, ending: &str) {
    let receipt: Value = serde_json::from_slice(
        &std::fs::read(env.workspace_root().join("native-control-receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["exit_code"], 0);
    assert_eq!(receipt["closed"], !ending.starts_with("disconnect"));
    assert!(receipt["states"]
        .as_array()
        .unwrap()
        .iter()
        .any(|state| state == "BUSY"));
    assert!(receipt["states"]
        .as_array()
        .unwrap()
        .iter()
        .any(|state| state == "READY"));
    #[cfg(unix)]
    assert_eq!(receipt["terminal_restored"], true);
    #[cfg(windows)]
    assert!(receipt["terminal_restored"].is_null());
}

fn assert_native_transcript_changes(env: &TestEnv, terminal: &mut pty_expect::PtySession) {
    let marker = common::turn_status_marker(terminal);
    terminal
        .send("PARITY_SCENARIO:todo_write_roundtrip\r")
        .unwrap();
    common::expect_turn_complete_after(
        terminal,
        &marker,
        common::DEFAULT_TIMEOUT,
        "terminal persisted its todos",
    );
    assert!(
        !env.workspace_root().join("standalone-todos.json").exists(),
        "managed TodoWrite must not modify the standalone override"
    );
    publish_fixture(env.workspace_root().join("native-tasks-written"), "ready");
    let ready = env.workspace_root().join("native-history-revision-ready");
    wait_file(&ready);
    let tasks: Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    assert_eq!(
        tasks["result"]["snapshot"]["todos"][0]["content"],
        "Write parser",
        "{tasks}\n{}",
        terminal.render(common::screen_contents)
    );
    let original =
        std::fs::read_to_string(env.workspace_root().join("native-control-ready")).unwrap();
    for (index, command, expected) in [
        (0, "/clear --confirm".to_string(), "Session cleared"),
        (1, format!("/resume {original}"), "Session resumed"),
        (
            2,
            "/session fork managed-branch".to_string(),
            "Session forked",
        ),
    ] {
        terminal.send(&format!("{command}\r")).unwrap();
        common::expect_screen(
            terminal,
            |screen| screen.contains(expected),
            common::DEFAULT_TIMEOUT,
            expected,
        );
        std::fs::write(
            env.workspace_root()
                .join(format!("native-identity-{index}")),
            "query",
        )
        .unwrap();
        let answer = env
            .workspace_root()
            .join(format!("native-identity-{index}.json"));
        wait_file(&answer);
        let status: Value = serde_json::from_slice(&std::fs::read(answer).unwrap()).unwrap();
        let reply = &status["tasks"];
        assert_eq!(reply["result"]["sessionId"], original, "{reply}");
        let todos = reply["result"]["snapshot"]
            .get("todos")
            .expect("task observation must report todos");
        if index == 1 {
            assert_eq!(
                todos, &tasks["result"]["snapshot"]["todos"],
                "resume must restore the original todos"
            );
        } else {
            assert!(
                todos.is_null(),
                "new and forked sessions must not show previous todos: {todos}"
            );
        }
        let durable = status["durableSessionId"]
            .as_str()
            .expect("active durable session ID");
        if index == 1 {
            assert_eq!(
                durable, original,
                "resume must restore the chosen transcript"
            );
        } else {
            assert_ne!(durable, original, "new/fork must replace the transcript");
        }
    }
}

fn assert_direct_provider_prefix(env: &TestEnv, prompt: &str) {
    // Compare the final provider request, not a prompt-builder mock. Both
    // paths use the same workspace, identity, model and permission policy.
    let managed: Value = serde_json::from_str(&env.captured_message_bodies()[0]).unwrap();
    let mut direct = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_screen(
        &direct,
        |screen| screen.contains('❯'),
        common::DEFAULT_TIMEOUT,
        "direct comparison prompt",
    );
    let marker = common::turn_status_marker(&direct);
    direct.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(
        &direct,
        &marker,
        common::DEFAULT_TIMEOUT,
        "direct comparison turn",
    );
    let requests = env.captured_message_bodies();
    assert_eq!(requests.len(), 2);
    let direct_request: Value = serde_json::from_str(&requests[1]).unwrap();
    assert_eq!(
        managed["system"], direct_request["system"],
        "hosting must not change the system prefix"
    );
    assert_eq!(
        managed["tools"], direct_request["tools"],
        "hosting must not change the tool prefix"
    );
    direct.send("/exit\r").unwrap();
    assert_eq!(direct.expect_eof().unwrap(), 0);
}

async fn message(lines: &mut Lines) -> Value {
    if let Some(message) = lines.requests.pop_front() {
        return message;
    }
    let controller = Arc::clone(&lines.incoming);
    let message =
        tokio::task::spawn_blocking(move || controller.next_notification(Duration::from_secs(30)))
            .await
            .unwrap()
            .expect("managed ACP message");
    assert!(
        !message["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("_nexus/host_")),
        "private lifecycle frames must stay inside the managed adapter: {message}"
    );
    message
}

async fn request(
    writer: &ControlWriter,
    lines: &mut Lines,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let call = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    writer.send_raw(call);
    let mut pending = VecDeque::new();
    loop {
        let reply = message(lines).await;
        if reply.get("method").is_some() {
            if reply.get("id").is_some() {
                // A server request may precede the initialize response. Keep
                // it for the actual client interaction, rather than discard.
                pending.push_back(reply);
            }
            continue;
        }
        assert_eq!(reply["id"], id, "unexpected control response: {reply}");
        lines.requests.extend(pending);
        return reply;
    }
}

#[test]
#[ignore = "real terminal fixture invoked only by the managed journeys"]
fn native_host_fixture() {
    let cwd = std::env::current_dir().unwrap();
    let agent = engine_host::agent_name_under(&cwd);
    let binary = std::env::var("SCODE_NATIVE_FIXTURE_BIN").unwrap();
    let ending = std::env::var("SCODE_NATIVE_FIXTURE_END").unwrap();
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap();
    let bundle = std::env::var("NEXUS_A2A_TEST_CERT_DIR").unwrap();
    let credential = runtime::nexus_mailbox::AgentCredential::load(&bundle).unwrap();
    let controller_name = credential.agent.clone();
    let home = common::node_home::NodeHome::new(
        "dual-input",
        &endpoint,
        &controller_name,
        Path::new(&bundle),
    );
    let client = runtime::nexus_mailbox::Config {
        endpoint,
        agent: credential.agent,
        tls: credential.tls,
    }
    .connect()
    .unwrap();
    #[cfg(unix)]
    let before = nix::sys::termios::tcgetattr(std::io::stdin()).unwrap();
    let (exit, (closed, states)) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mode = if ending.starts_with("permissions") || ending == "switch" {
                "workspace-write"
            } else {
                "read-only"
            };
            let mut command = tokio::process::Command::new(binary);
            if ending == "switch" {
                command.env("SUDOCODE_TODO_STORE", cwd.join("standalone-todos.json"));
            }
            let mut child = command
                .args([
                    "managed",
                    "--controller-agent-name",
                    &controller_name,
                    "--",
                    "--auth",
                    "api-key",
                    "--model",
                    "sonnet",
                    "--permission-mode",
                    mode,
                ])
                .envs(home.env())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            // This is only the test's OS parent; the product does not spawn a
            // second scode or proxy its terminal through the service.
            tokio::join!(
                child.wait(),
                native_control_client(client, &cwd, &agent, &ending)
            )
        });
    let exit = exit.unwrap();
    #[cfg(unix)]
    let restored = {
        use nix::sys::termios::{tcgetattr, LocalFlags};
        let after = tcgetattr(std::io::stdin()).unwrap();
        let terminal_modes = LocalFlags::ICANON | LocalFlags::ECHO;
        Some(before.local_flags & terminal_modes == after.local_flags & terminal_modes)
    };
    #[cfg(windows)]
    let restored: Option<bool> = None;
    std::fs::write(cwd.join("native-control-receipt.json"), serde_json::to_vec(&json!({"exit_code":exit.code(),"closed":closed,"states":states,"terminal_restored":restored})).unwrap()).unwrap();
    assert_eq!(exit.code(), Some(0));
    assert!(
        restored != Some(false),
        "native CLI left the terminal in raw mode"
    );
}

async fn cancel_native_turn(cwd: &Path, sid: &str, writer: &ControlWriter, lines: &mut Lines) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !cwd.join("native-cancel-request").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "native stream never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = request(
        writer,
        lines,
        10,
        "_sudocode/session/status",
        json!({"sessionId":sid}),
    )
    .await;
    assert_eq!(
        snapshot["result"]["foreground"]["state"], "running",
        "status must stay responsive during an active turn: {snapshot}"
    );
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}});
    writer.send_raw(cancel);
    loop {
        let snapshot = request(
            writer,
            lines,
            11,
            "_sudocode/session/status",
            json!({"sessionId":sid}),
        )
        .await;
        if snapshot["result"]["foreground"]["state"] == "idle" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancel did not stop the active native turn: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(cwd.join("native-cancelled"), "cancelled").unwrap();
}

async fn observe_busy(client: &NexusVfsClient, started: &Value, cwd: &Path) {
    wait_client_file(&cwd.join("native-observe-busy")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let bytes = client
            .call(
                "managed_agent.get_session_v1",
                json!({"session_id":started["session_id"]})
                    .to_string()
                    .as_bytes(),
                "",
            )
            .unwrap();
        let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
        if snapshot["state"] == "busy" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "managed state did not follow the gated running turn: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::write(cwd.join("native-busy-observed"), "observed").unwrap();
}

async fn observed_tasks(writer: &ControlWriter, lines: &mut Lines, sid: &str, id: u64) -> Value {
    request(
        writer,
        lines,
        id,
        "_sudocode/session/tasks",
        json!({"sessionId":sid}),
    )
    .await
}

async fn observe_transcript_switches(
    cwd: &Path,
    sid: &str,
    writer: &ControlWriter,
    lines: &mut Lines,
) {
    wait_client_file(&cwd.join("native-tasks-written")).await;
    let original = observed_tasks(writer, lines, sid, 60).await;
    let initial = request(
        writer,
        lines,
        30,
        "_sudocode/session/recover",
        json!({"sessionId":sid}),
    )
    .await;
    let mut revision = initial["result"]["history"]["revision"].clone();
    assert!(revision.is_string(), "{initial}");
    publish_fixture(
        cwd.join("native-history-revision-ready"),
        serde_json::to_vec(&original).unwrap(),
    );
    for index in 0..3 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !cwd.join(format!("native-identity-{index}")).exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session switch never finished"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let snapshot = request(
            writer,
            lines,
            20 + index,
            "_sudocode/session/status",
            json!({"sessionId":sid}),
        )
        .await;
        assert!(
            snapshot.get("result").is_some(),
            "stable control address must survive a transcript switch: {snapshot}"
        );
        let stale = request(
            writer,
            lines,
            40 + index,
            "_sudocode/session/recover",
            json!({"sessionId":sid,"revision":revision}),
        )
        .await;
        assert!(
            stale.get("error").is_some(),
            "old pages must not cross a transcript switch: {stale}"
        );
        let recovery = request(
            writer,
            lines,
            50 + index,
            "_sudocode/session/recover",
            json!({"sessionId":sid}),
        )
        .await;
        assert_eq!(
            recovery["result"]["history"]["sessionId"], snapshot["result"]["durableSessionId"],
            "the original ACP address recovers the current transcript: {recovery}"
        );
        revision = recovery["result"]["history"]["revision"].clone();
        assert!(revision.is_string());
        let tasks = observed_tasks(writer, lines, sid, 61 + index).await;
        let mut status = snapshot["result"].clone();
        status["tasks"] = tasks;
        publish_fixture(
            cwd.join(format!("native-identity-{index}.json")),
            serde_json::to_vec(&status).unwrap(),
        );
    }
}

async fn native_control_client(
    client: Arc<NexusVfsClient>,
    cwd: &Path,
    agent: &str,
    ending: &str,
) -> (bool, Vec<String>) {
    let lookup = Arc::clone(&client);
    let name = agent.to_string();
    let started = tokio::task::spawn_blocking(move || {
        session_controller::wait_native_session(&lookup, &name)
    })
    .await
    .unwrap();
    std::fs::write(cwd.join("native-admitted"), "ready").unwrap();
    let writer = Arc::new(Controller::attach_raw(&client, &started, ""));
    let mut lines = Lines {
        incoming: Arc::clone(&writer),
        requests: VecDeque::new(),
    };
    let mut states = vec![started["state"].as_str().unwrap().to_uppercase()];
    await_late_initialization(cwd, ending).await;
    let sid = writer.session_id().to_string();
    native_control_handshake(cwd, &sid, &writer, &mut lines, ending == "switch").await;
    if matches!(
        ending,
        "close" | "disconnect" | "cancel" | "disconnect-active" | "switch"
    ) {
        observe_busy(&client, &started, cwd).await;
        states.push("BUSY".into());
    }
    if ending.starts_with("questions") {
        question_client(cwd, &writer, &mut lines).await;
    }
    if ending == "inputs" {
        input_client(cwd, &sid, &writer, &mut lines).await;
    }
    if ending.starts_with("subscription") {
        subscription_client(
            cwd,
            &sid,
            &writer,
            &mut lines,
            ending == "subscription-projection",
        )
        .await;
    }
    if ending.starts_with("permissions") {
        permission_client(cwd, &writer, &mut lines).await;
    }
    if ending == "cancel" {
        cancel_native_turn(cwd, &sid, &writer, &mut lines).await;
    }
    if ending == "switch" {
        observe_transcript_switches(cwd, &sid, &writer, &mut lines).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !cwd.join("native-control-finish").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "terminal journey never finished"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let snapshot = request(
        &writer,
        &mut lines,
        7,
        "_sudocode/session/status",
        json!({"sessionId":sid}),
    )
    .await;
    assert!(snapshot.get("result").is_some(), "{snapshot}");
    let closed = !ending.starts_with("disconnect");
    if closed {
        let response = request(
            &writer,
            &mut lines,
            8,
            "session/close",
            json!({"sessionId":sid}),
        )
        .await;
        assert!(response.get("result").is_some(), "{response}");
    }
    drop(lines);
    let controller =
        Arc::into_inner(writer).expect("native client owns the last controller handle");
    tokio::task::spawn_blocking(move || {
        if closed {
            controller.wait_closed();
        } else {
            drop(controller);
        }
    })
    .await
    .expect("join native controller");
    (closed, states)
}

async fn await_late_initialization(cwd: &Path, ending: &str) {
    // Start the real terminal first; initialize ACP only after a human can
    // already see the pending request. This proves current-state delivery.
    if let Some(kind) = ending.strip_suffix("-late") {
        let file = if kind == "questions" {
            "native-question-visible-0"
        } else {
            "native-permission-visible-0"
        };
        wait_client_file(&cwd.join(file)).await;
    }
}

async fn native_control_handshake(
    cwd: &Path,
    sid: &str,
    writer: &ControlWriter,
    lines: &mut Lines,
    observe_tasks: bool,
) {
    let capabilities = if observe_tasks {
        json!({"_meta":{"sudocode":{
            "tasks":{"version":1}, "sessionCron":{"version":1},
            "memoryManagement":{"version":1}, "vaultApproval":{"version":1},
            "ownerBrowser":{"version":1, "port":8844, "sessionId":sid}
        }}})
    } else {
        json!({})
    };
    let init = request(
        writer,
        lines,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":capabilities}),
    )
    .await;
    let meta = &init["result"]["_meta"]["sudocode"];
    assert_eq!(
        meta["tasks"]["version"].as_u64(),
        observe_tasks.then_some(1)
    );
    assert_eq!(meta["sessionRecovery"]["version"], 1);
    for capability in [
        "sessionCron",
        "memoryManagement",
        "hostSkills",
        "vaultApproval",
        "ownerBrowser",
    ] {
        assert!(meta.get(capability).is_none(), "{meta}");
    }
    assert_eq!(
        init["result"]["_meta"]["sudocode"]["nativeTerminalControl"]["inputOwner"],
        "shared"
    );
    let list = request(writer, lines, 2, "session/list", json!({})).await;
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["result"]["sessions"][0]["sessionId"], sid);
    for (id, method, params) in [
        (3, "session/new", json!({"cwd":cwd,"mcpServers":[]})),
        (
            4,
            "_sudocode/session/cron",
            json!({"sessionId":sid,"bindingId":"1b8b6028-05a8-46c0-a0bf-b17c39199588","operation":{"op":"list"}}),
        ),
        (
            5,
            "session/setPermissionMode",
            json!({"sessionId":sid,"permissionMode":"danger-full-access"}),
        ),
        (
            8,
            "_sudocode/session/memory",
            json!({"sessionId":sid,"operation":{"op":"list"}}),
        ),
    ] {
        let denied = request(writer, lines, id, method, params).await;
        assert_eq!(
            denied["error"]["code"], -32602,
            "native input ownership must reject {method}: {denied}"
        );
    }
    let snapshot = request(
        writer,
        lines,
        6,
        "_sudocode/session/status",
        json!({"sessionId":sid}),
    )
    .await;
    assert!(snapshot.get("result").is_some(), "{snapshot}");
    publish_fixture(cwd.join("native-control-ready"), sid);
}
