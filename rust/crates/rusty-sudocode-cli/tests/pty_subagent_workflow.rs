//! Exercise the interactive parent → preset → file tools → parent result chain.
mod common;
#[path = "support/wire_requests.rs"]
#[allow(dead_code)]
mod wire_requests;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    time::Duration,
};

use common::TestEnv;
use serde_json::Value;

#[test]
fn background_verification_reports_without_another_user_prompt() {
    run_background_verification(Workflow::Background);
}

#[test]
fn synchronous_verification_auto_backgrounds_and_reports() {
    run_background_verification(Workflow::AutoBackground);
}

#[test]
fn background_result_queues_while_parent_is_busy() {
    run_background_verification(Workflow::BusyParent);
}

/// Live behavior evaluation: the task asks for a monitoring workflow without
/// naming any tool or preset. Keep model choice out of deterministic CI.
#[test]
#[ignore = "live delegation evaluation"]
fn claude_proactively_delegates_ci_monitoring() {
    run_background_verification(Workflow::Natural);
}

#[derive(Clone, Copy)]
enum Workflow {
    Background,
    AutoBackground,
    BusyParent,
    Natural,
}

#[test]
fn parallel_agents_preserve_active_staging_and_publish_results() {
    let env = TestEnv::new_mock("parallel-agent-publication");
    let evidence = format!(
        "CHILD_EVIDENCE_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fs::write(env.workspace_root().join("evidence.txt"), &evidence).unwrap();
    let store = env.workspace_root().join(".sudocode-agents");
    fs::create_dir_all(&store).unwrap();
    let active = store.join("active-upload.tmp");
    let mut staging = fs::File::create(&active).unwrap();
    staging.write_all(b"active producer").unwrap();

    let batch: Vec<_> = (0..3)
        .map(|index| {
            serde_json::json!({
                "id": format!("publication-{index}"),
                "name": "agent_spawn",
                "input": {
                    "description": format!("read evidence {index}"),
                    "subagent_type": "Explore",
                    "model": "claude-sonnet",
                    "auth_mode": "api-key",
                    "run_in_background": false,
                    "prompt": format!("PARITY_SCENARIO:subagent_workflow_child Read evidence.txt and return its actual contents. Child fixture {index}."),
                },
            })
        })
        .collect();
    let mut parent = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "ready");
    let before = common::turn_status_marker(&parent);
    let prompt = env.prompt(
        &format!(
            "Run these synchronous agents. TOOL_BATCH:{}",
            serde_json::to_string(&batch).unwrap()
        ),
        "tool_concurrency",
    );
    parent.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(
        &parent,
        &before,
        Duration::from_mins(3),
        "parallel children completed",
    );
    parent.send("/exit\r").unwrap();
    assert_eq!(parent.expect_eof().unwrap(), 0);

    // This producer owns an open staging file throughout the agent launches.
    // Launch-time directory cleanup must not unlink its in-flight publication.
    staging.write_all(b" completed").unwrap();
    drop(staging);
    let published = store.join("published-upload.json");
    fs::rename(&active, &published).expect("active staging survives parallel agent launches");
    assert_eq!(fs::read(&published).unwrap(), b"active producer completed");

    let outputs = manifests(&env);
    assert_eq!(outputs.len(), 3, "all three children published a manifest");
    for output in outputs {
        assert_eq!(output["status"], "completed", "{output}");
        assert!(output["result"].as_str().unwrap().contains(&evidence));
        assert!(fs::read_to_string(output["outputFile"].as_str().unwrap())
            .unwrap()
            .contains(&evidence));
    }
    let requests: Vec<Value> = env
        .captured_message_bodies()
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .collect();
    assert_distinct_agent_conversations(&requests, batch.len());
    let mut starts = BTreeSet::new();
    let mut results = BTreeMap::new();
    for request in &requests {
        for block in wire_requests::request_tool_blocks(request) {
            if block["type"] == "tool_use"
                && tools::canonicalize_tool_name(block["name"].as_str().unwrap()) == "agent_spawn"
            {
                starts.insert(block["id"].as_str().unwrap().to_owned());
            }
            if block["type"] == "tool_result" {
                results.insert(block["tool_use_id"].as_str().unwrap().to_owned(), block);
            }
        }
    }
    assert_eq!(
        starts.len(),
        3,
        "no failed spawn may cause a fourth attempt"
    );
    for id in starts {
        let result = results.get(&id).expect("each child returned to the parent");
        assert_ne!(result["is_error"], true, "{result}");
        let output: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert_eq!(output["status"], "completed");
    }
}

fn assert_distinct_agent_conversations(requests: &[Value], expected_children: usize) {
    let mut parent_sessions = BTreeSet::new();
    let mut child_sessions = BTreeMap::<usize, BTreeSet<String>>::new();
    for request in requests {
        let messages = request["messages"].as_array().unwrap();
        let first = messages
            .iter()
            .find(|message| message["role"] == "user")
            .unwrap();
        let content = first["content"].to_string();
        let metadata: Value =
            serde_json::from_str(request["metadata"]["user_id"].as_str().unwrap()).unwrap();
        let session = metadata["session_id"].as_str().unwrap();
        if content.contains("TOOL_BATCH:") {
            parent_sessions.insert(session.to_owned());
        } else if content.contains("PARITY_SCENARIO:subagent_workflow_child") {
            let index = (0..expected_children)
                .find(|index| content.contains(&format!("Child fixture {index}.")))
                .expect("the mock request identifies the isolated child");
            child_sessions
                .entry(index)
                .or_default()
                .insert(session.to_owned());
        }
    }
    assert_eq!(parent_sessions.len(), 1, "the parent keeps the same ID");
    assert_eq!(
        child_sessions.len(),
        expected_children,
        "all children sent requests"
    );
    assert!(child_sessions.values().all(|sessions| sessions.len() == 1));
    let sessions: BTreeSet<_> = child_sessions.into_values().flatten().collect();
    assert_eq!(
        sessions.len(),
        expected_children,
        "siblings have independent checkpoints"
    );
    assert!(sessions.is_disjoint(&parent_sessions));
}

#[test]
fn coordinator_does_not_duplicate_completion() {
    let env = TestEnv::new("coordinator-completion");
    let evidence = "COORDINATOR_CHILD_EVIDENCE_7531";
    fs::write(env.workspace_root().join("evidence.txt"), evidence).unwrap();
    let mut parent = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("SUDOCODE_COORDINATOR_MODE", "1"),
        ],
    );
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "coordinator ready");
    let prompt = env.prompt("Use agent_spawn with agent Explore and run_in_background true to read evidence.txt and return its exact contents. Finish your turn after spawning, without polling. When the completion arrives, report it verbatim.", "subagent_workflow");
    parent.send(&format!("{prompt}\r")).unwrap();
    parent.set_default_timeout(Duration::from_mins(3));
    parent
        .expect(evidence)
        .expect("coordinator must receive actual child evidence");
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "coordinator result");
    parent.send("/exit\r").unwrap();
    assert_eq!(parent.expect_eof().unwrap(), 0);
    assert_parent_prefix_stable(&env);
}

fn run_background_verification(workflow: Workflow) {
    let auto_background = matches!(workflow, Workflow::AutoBackground);
    let natural = matches!(workflow, Workflow::Natural);
    let busy_parent = matches!(workflow, Workflow::BusyParent);
    let env = TestEnv::new("background-verification-evidence");
    let evidence = format!(
        "CI-{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fs::write(env.workspace_root().join("ci-result.txt"), &evidence).unwrap();
    let mut parent = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("SUDOCODE_AGENT_AUTO_BG_SECS", "1"),
            ("SUDOCODE_COORDINATOR_MODE", "0"),
        ],
    );
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "ready");
    let before = common::turn_status_marker(&parent);
    let prompt = if natural {
        "CI is still running. Please monitor it while we continue working here; this chat needs to stay available. The local CI fixture becomes ready when ci-ready appears; ci-result.txt then contains the build result. Inspect and report the result as soon as CI is ready, without me having to ask again. For now, just let me know monitoring is underway.".to_string()
    } else {
        format!("Use agent_spawn with agent Verification and run_in_background {}. Its task: run `while [ ! -f ci-ready ]; do sleep 0.2; done; cat ci-result.txt` in bash and report the file content exactly. This simulates waiting for CI. After the spawn returns, tell me it is running and finish your turn immediately. Do not use pid_output or wait in the parent. When the result arrives, report it verbatim.", !auto_background)
    };
    parent
        .send(&format!("{}\r", env.prompt(&prompt, "subagent_workflow")))
        .unwrap();
    common::expect_turn_complete_after(
        &parent,
        &before,
        Duration::from_mins(3),
        "background launch",
    );
    assert_eq!(manifests(&env).len(), 1, "child must actually launch");
    if natural {
        eprintln!(
            "Proactive delegation selected {}",
            manifests(&env)[0]["subagentType"]
        );
    } else {
        assert_eq!(manifests(&env)[0]["subagentType"], "Verification");
    }
    exercise_parent_work(&env, &mut parent, busy_parent);
    let before = common::turn_status_marker(&parent);
    fs::write(env.workspace_root().join("ci-ready"), "ready").unwrap();
    wait_for_child_evidence(&env, &evidence);
    if busy_parent {
        assert_eq!(
            common::turn_status_marker(&parent),
            before,
            "background completion must not interrupt the parent"
        );
        fs::write(env.workspace_root().join("parent-release"), "ready").unwrap();
        parent.set_default_timeout(Duration::from_mins(3));
        parent
            .expect(&evidence)
            .expect("parent must report the queued evidence");
        common::expect_input_line_cleared(
            &parent,
            Duration::from_secs(15),
            "queued result complete",
        );
    }
    common::expect_turn_complete_after(
        &parent,
        &before,
        if env.is_live() {
            Duration::from_mins(3)
        } else {
            Duration::from_secs(15)
        },
        "automatic result delivery",
    );
    assert!(
        common::screen_contains(&parent.render(common::screen_contents), &evidence),
        "{}",
        common::screen_tail(&parent, 4000)
    );
    parent.send("/exit\r").unwrap();
    assert_eq!(parent.expect_eof().unwrap(), 0);
    if busy_parent {
        assert_foreground_completion(&env);
    }
    assert_parent_prefix_stable(&env);
}

fn assert_parent_prefix_stable(env: &TestEnv) {
    if env.is_live() {
        return;
    }
    let requests: Vec<Value> = env
        .captured_message_bodies()
        .iter()
        .map(|body| serde_json::from_str::<Value>(body).unwrap())
        .filter(|body| {
            body["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "agent_spawn"))
        })
        .collect();
    assert!(
        requests.len() >= 3,
        "parent launch, follow-up, and notification must reach the provider"
    );
    for request in &requests[1..] {
        assert_eq!(
            request["tools"], requests[0]["tools"],
            "tools prefix changed"
        );
        assert_eq!(
            request["system"], requests[0]["system"],
            "system prefix changed"
        );
    }
    let notifications = requests
        .iter()
        .filter(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"].as_array().is_some_and(|content| {
                            content.iter().any(|block| {
                                block["text"]
                                    .as_str()
                                    .is_some_and(|text| text.contains("<task-notification>"))
                            })
                        })
                })
        })
        .count();
    let occurrences: usize = requests
        .iter()
        .flat_map(|request| request["messages"].as_array().unwrap())
        .filter(|message| message["role"] == "user")
        .flat_map(|message| message["content"].as_array().unwrap())
        .filter_map(|block| block["text"].as_str())
        .map(|text| text.matches("<task-notification>").count())
        .sum();
    assert_eq!(
        occurrences, 1,
        "coordinator and event bridge must not duplicate the notification"
    );
    assert_eq!(
        notifications, 1,
        "deliver the result once, after the parent is ready"
    );
}

/// The spawn and collection cards say what happened, not the raw manifest.
fn assert_agent_cards(shown: &str) {
    let cards = without_escapes(shown);
    for card in [
        "AgentSpawn · Verification · ",
        "Running in background · pid ",
        "PidOutput · ",
    ] {
        assert!(
            cards.contains(card),
            "sub-agent cards show {card:?}: {cards}"
        );
    }
    for noise in ["laneEvents", "manifestFile", "derivedState", "createdAt"] {
        assert!(
            !shown.contains(noise),
            "sub-agent cards hide manifest field {noise}: {cards}"
        );
    }
}

/// Terminal output as text: drop CSI/OSC sequences and other escapes.
fn without_escapes(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    text
}

fn manifests(env: &TestEnv) -> Vec<Value> {
    fs::read_dir(env.workspace_root().join(".sudocode-agents"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| serde_json::from_slice(&fs::read(entry.path()).ok()?).ok())
        .filter(|manifest: &Value| manifest.get("agentId").is_some())
        .collect()
}

#[test]
fn explicitly_collected_result_does_not_trigger_another_turn() {
    let env = TestEnv::new("collected-background-result");
    let evidence = "COLLECTED_CHILD_EVIDENCE_9274";
    fs::write(env.workspace_root().join("ci-result.txt"), evidence).unwrap();
    let mut parent = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "ready");
    let before = common::turn_status_marker(&parent);
    let prompt = env.prompt("COLLECT_RESULT: Use agent_spawn with agent Verification and run_in_background true to run `while [ ! -f ci-ready ]; do sleep 0.2; done; cat ci-result.txt` in bash. Then explicitly use pid_output with block true to retrieve its result, and report it verbatim.", "subagent_workflow");
    parent.send(&format!("{prompt}\r")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_mins(3);
    while manifests(&env).is_empty() {
        assert!(std::time::Instant::now() < deadline, "child did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    fs::write(env.workspace_root().join("ci-ready"), "ready").unwrap();
    common::expect_turn_complete_after(
        &parent,
        &before,
        Duration::from_mins(3),
        "explicit result collection",
    );
    // Results are append-only transcript output and may already have scrolled
    // out of the viewport when ConPTY publishes the completed-turn footer.
    // `expect` returns the stream up to the match, which holds both cards.
    let shown = parent.expect(evidence).unwrap_or_else(|error| {
        panic!(
            "collected evidence must reach the terminal: {error}\n{}",
            common::screen_tail(&parent, 4000)
        )
    });
    assert_agent_cards(&shown);
    let before = common::turn_status_marker(&parent);
    parent
        .send("While CI runs, what is 17 + 25? Answer the number only.\r")
        .unwrap();
    common::expect_turn_complete_after(&parent, &before, Duration::from_mins(3), "next user turn");
    parent.send("/exit\r").unwrap();
    assert_eq!(parent.expect_eof().unwrap(), 0);
    let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .expect("saved parent transcript");
    let saved = runtime::Session::load_from_path(&path).unwrap();
    assert!(
        saved
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|block| {
                matches!(block, runtime::ContentBlock::ToolResult { tool_name, output, .. }
                if tool_name == "pid_output" && output.contains(evidence))
            }),
        "the parent must persist the explicitly collected child result"
    );
    assert!(
        saved.messages().iter().any(|message| {
            message.role == runtime::MessageRole::Assistant
                && message.blocks.iter().any(|block| {
                    matches!(block, runtime::ContentBlock::Text { text } if text.contains(evidence))
                })
        }),
        "the parent must report the collected evidence in its answer"
    );
    if env.is_mock() {
        let requests: Vec<Value> = env
            .captured_message_bodies()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert!(
            requests.iter().any(|request| request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["content"].to_string().contains("workflow_collect"))),
            "parent must actually collect the result"
        );
        assert!(
            !requests.iter().any(|request| request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "user")
                .any(|message| message["content"]
                    .to_string()
                    .contains("<task-notification>"))),
            "do not re-deliver a result already collected by the parent"
        );
    }
}

#[test]
fn resumed_explore_returns_file_evidence() {
    let env = TestEnv::new("resumed-explore-evidence");
    let evidence = format!(
        "EVIDENCE-{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    fs::write(env.workspace_root().join("evidence.txt"), &evidence).unwrap();

    let mut first = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&first, Duration::from_secs(15), "fresh session");
    first.send("/exit\r").unwrap();
    assert_eq!(first.expect_eof().unwrap(), 0);

    let mut parent = env.spawn_with_env(
        &["--resume", "--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    common::expect_input_line_cleared(&parent, Duration::from_secs(15), "resumed session");
    let before = common::turn_status_marker(&parent);
    parent.send(&format!("{}\r", env.prompt("Use agent_spawn with agent Explore and run_in_background false to read evidence.txt and report its exact contents. Only the child should read the file. Then report the child's result verbatim.", "subagent_workflow"))).unwrap();
    common::expect_turn_complete_after(
        &parent,
        &before,
        Duration::from_mins(4),
        "resumed Explore result",
    );
    let children = manifests(&env);
    assert_eq!(children.len(), 1, "expected one child: {children:?}");
    let child = &children[0];
    assert_eq!(child["subagentType"], "Explore", "{child}");
    assert_eq!(child["status"], "completed", "{child}");
    assert!(child["toolUses"].as_u64().unwrap_or(0) > 0, "{child}");
    assert!(
        child["result"]
            .as_str()
            .unwrap_or_default()
            .contains(&evidence),
        "{child}"
    );
    assert!(
        common::screen_contains(&parent.render(common::screen_contents), &evidence),
        "{}",
        common::screen_tail(&parent, 4000)
    );
    parent.send("/exit\r").unwrap();
    assert_eq!(parent.expect_eof().unwrap(), 0);
}

fn exercise_parent_work(env: &TestEnv, parent: &mut pty_expect::PtySession, busy_parent: bool) {
    let before = common::turn_status_marker(parent);
    if busy_parent {
        parent.send("HOLD_PARENT: while CI runs, use bash yourself to run `touch parent-ready; while [ ! -f parent-release ]; do sleep 0.2; done; echo PARENT_WORK_FINISHED`. Then report that command's output.\r").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_mins(3);
        while !env.workspace_root().join("parent-ready").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "parent did not start independent work"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        // Inspect the child during a foreground tool, then dismiss the view.
        // Escape belongs to the browser and must not cancel that tool/turn.
        parent.send("\x1b[B").unwrap();
        common::expect_screen(
            parent,
            |s| s.contains("Enter to view"),
            Duration::from_secs(30),
            "background footer selected",
        );
        parent.send("\r").unwrap();
        common::expect_screen(
            parent,
            |s| s.contains("Enter details"),
            Duration::from_secs(30),
            "task browser during parent tool",
        );
        parent.send("\x1b").unwrap();
        // The foreground spinner intentionally keeps animating: wait for
        // browser dismissal and the empty input, not a stationary whole screen.
        common::expect_screen(
            parent,
            |screen| !screen.contains("Enter details") && common::input_line_of(screen).is_empty(),
            Duration::from_secs(30),
            "back to running parent input",
        );
        assert!(!parent
            .render(common::screen_contents)
            .contains("[Interrupted"));
    } else {
        parent
            .send("While CI runs, what is 17 + 25? Answer the number only.\r")
            .unwrap();
        common::expect_turn_complete_after(
            parent,
            &before,
            Duration::from_mins(3),
            "independent parent work",
        );
        assert!(parent.render(common::screen_contents).contains("42"));
    }
}

fn assert_foreground_completion(env: &TestEnv) {
    // A fast queued follow-up can scroll the foreground card out of the
    // viewport between polls. Verify its actual persisted result instead.
    let path = common::find_session_transcript(&env.workspace_root().join(".scode/sessions"))
        .expect("saved parent transcript");
    let saved = runtime::Session::load_from_path(&path).unwrap();
    assert!(
        saved
            .messages()
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|block| {
                let runtime::ContentBlock::ToolResult {
                    tool_name, output, ..
                } = block
                else {
                    return false;
                };
                tool_name.eq_ignore_ascii_case("bash")
                    && serde_json::from_str::<Value>(output).is_ok_and(|result| {
                        result["exit_code"] == 0
                            && result["stdout"]
                                .as_str()
                                .is_some_and(|text| text.trim() == "PARENT_WORK_FINISHED")
                    })
            }),
        "foreground tool must finish normally after task view dismissal"
    );
}

fn wait_for_child_evidence(env: &TestEnv, evidence: &str) {
    let deadline = std::time::Instant::now() + Duration::from_mins(3);
    loop {
        let children = manifests(env);
        if children.iter().any(|child| child["status"] == "completed") {
            assert!(
                children[0]["result"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(evidence),
                "{children:?}"
            );
            let transcript = children[0]["sessionFile"]
                .as_str()
                .expect("completed child exposes its saved transcript");
            assert!(fs::read_to_string(transcript).unwrap().contains(evidence));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "child did not finish: {children:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
