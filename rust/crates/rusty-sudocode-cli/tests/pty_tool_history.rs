//! Resume tool histories through the shared REPL/ACP engine and inspect the wire.
mod common;

use std::collections::HashSet;
use std::fs;

use common::TestEnv;
use runtime::{ContentBlock, ConversationMessage, MessageRole, Session};
use serde_json::Value;

fn call(id: &str) -> ConversationMessage {
    ConversationMessage::assistant(vec![ContentBlock::ToolUse {
        id: id.into(),
        name: "read_file".into(),
        input: r#"{"path":"fixture.txt"}"#.into(),
        thought_signature: None,
    }])
}

fn assert_pairs(body: &Value) {
    let mut pending = HashSet::new();
    for message in body["messages"].as_array().expect("messages") {
        if message["role"] == "assistant" {
            assert!(pending.is_empty(), "unanswered calls: {pending:?}");
            for block in message["content"].as_array().expect("blocks") {
                if block["type"] == "tool_use" {
                    assert!(pending.insert(block["id"].as_str().unwrap().to_owned()));
                }
            }
        } else {
            for block in message["content"].as_array().expect("blocks") {
                if block["type"] == "tool_result" {
                    let id = block["tool_use_id"].as_str().unwrap();
                    assert!(pending.remove(id), "unexpected tool_use_id {id}");
                }
            }
        }
    }
    assert!(pending.is_empty(), "unanswered final calls");
}

#[test]
fn resume_preserves_results_without_duplicate_or_unmatched_tool_ids() {
    let env = TestEnv::new_mock("tool-history-recovery");
    let root = env.workspace_root();
    let path = root.join("fixture.jsonl");
    let dump = root.join("requests");
    fs::create_dir_all(&dump).unwrap();
    let (healthy_prefix, source_results, created_file) = seed_legacy_tool_history(root, &path);
    let target = "claude-opus-4-6";

    // A second process must preserve the repair and all result content.
    for turn in 0..2 {
        let prompt = env.prompt(
            "Calculate 2+2 and reply with 'The answer is N', replacing N with the result.",
            "single_turn_text",
        );
        let mut cli = env.spawn_with_env(
            &[
                "--permission-mode",
                "read-only",
                "--resume",
                path.to_str().unwrap(),
            ],
            &[("SUDOCODE_DUMP_REQUESTS", dump.to_str().unwrap())],
        );
        common::expect_input_line_cleared(&cli, env.timeout(), "resume ready");
        if turn == 1 {
            let command = format!("/model {target}");
            cli.send(&command).expect("type model switch");
            common::expect_input_line(&cli, &command, env.timeout(), "model command typed");
            cli.send("\r").expect("submit model switch");
            cli.expect("Model updated").expect("model switch accepted");
            common::expect_input_line_cleared(&cli, env.timeout(), "input after switch");
        }
        let marker = common::turn_status_marker(&cli);
        cli.send(&prompt).expect("type resumed prompt");
        common::expect_input_line(&cli, "Calculate 2+2", env.timeout(), "prompt typed");
        cli.send("\r").expect("submit prompt");
        cli.expect("The answer is 4").expect("continued response");
        common::expect_turn_complete_after(&cli, &marker, env.timeout(), "turn finished");
        if turn == 1 {
            cli.send("/undo").expect("type undo");
            common::expect_input_line(&cli, "/undo", env.timeout(), "undo typed");
            cli.send("\r").expect("submit undo");
            cli.expect("Deleted")
                .expect("historical write can be undone");
            assert!(
                !created_file.exists(),
                "undo must preserve its source record"
            );
        }
        cli.send("/exit").expect("type exit");
        common::expect_input_line(&cli, "/exit", env.timeout(), "exit typed");
        cli.send("\r").expect("submit exit");
        assert_eq!(cli.expect_eof().expect("process exits"), 0);
        let restored = Session::load_from_path(&path).unwrap();
        assert_healthy_tool_history(&restored, &healthy_prefix);
        for source in &source_results {
            assert!(
                restored
                    .messages()
                    .iter()
                    .any(|message| message.blocks.contains(source)),
                "model projection must preserve structured source records: {source:?}"
            );
        }
        assert!(restored
            .messages()
            .iter()
            .any(|message| message.role == MessageRole::Assistant
                && message.blocks.iter().any(
                    |block| matches!(block, ContentBlock::Text { text } if text.contains('4'))
                )));
    }
    assert_resumed_tool_requests(&dump, target);
    let persisted = fs::read_to_string(&path).unwrap();
    assert!(persisted.contains("ORPHAN-RESULT-KEPT"));
    assert!(persisted.contains("DUPLICATE-RESULT-KEPT"));
}

fn assert_healthy_tool_history(restored: &Session, healthy_prefix: &[ConversationMessage]) {
    let content = |messages: &[ConversationMessage]| {
        messages
            .iter()
            .cloned()
            .map(|mut message| {
                message.history = None;
                message
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        content(&restored.messages()[..healthy_prefix.len()]),
        content(healthy_prefix),
        "repair must not rewrite healthy history, even across a model switch"
    );
}

fn healthy_tool_history(root: &std::path::Path) -> Session {
    let mut session = Session::new().with_workspace_root(root);
    session.push_user_text("Read fixture.txt").unwrap();
    let mut parallel = call("valid-user-result");
    parallel.blocks.extend(call("valid-tool-result").blocks);
    session.push_message(parallel).unwrap();
    let mut result = ConversationMessage::tool_result(
        "valid-user-result",
        "read_file",
        "VALID-USER-RESULT",
        false,
    );
    result.role = MessageRole::User;
    session.push_message(result).unwrap();
    session
        .push_message(ConversationMessage::tool_result(
            "valid-tool-result",
            "read_file",
            "VALID-TOOL-RESULT",
            false,
        ))
        .unwrap();
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "Read complete.".into(),
        }]))
        .unwrap();
    session
}

fn seed_legacy_tool_history(
    root: &std::path::Path,
    path: &std::path::Path,
) -> (
    Vec<ConversationMessage>,
    Vec<ContentBlock>,
    std::path::PathBuf,
) {
    let session = healthy_tool_history(root);
    let healthy_prefix = session.messages().to_vec();
    let mut messages = session.messages().to_vec();
    messages.push(ConversationMessage::tool_result(
        "missing-call",
        "read_file",
        "ORPHAN-RESULT-KEPT",
        false,
    ));
    messages.push(call("late-result"));
    messages.push(ConversationMessage::user_text(
        "The previous turn was interrupted.",
    ));
    messages.push(ConversationMessage::tool_result(
        "late-result",
        "read_file",
        "LATE-RESULT-KEPT",
        false,
    ));
    messages.push(call("duplicate-result"));
    messages.push(ConversationMessage::tool_result(
        "duplicate-result",
        "read_file",
        "FIRST-RESULT-KEPT",
        false,
    ));
    messages.push(ConversationMessage::tool_result(
        "duplicate-result",
        "read_file",
        "DUPLICATE-RESULT-KEPT",
        true,
    ));
    let created_file = root.join("undo.txt");
    fs::write(&created_file, "created before resume\n").unwrap();
    messages.push(ConversationMessage::tool_result(
        "historical-write",
        "write_file",
        serde_json::json!({
            "type": "create",
            "filePath": created_file,
            "content": "created before resume\n",
            "originalFile": null,
            "structuredPatch": [],
        })
        .to_string(),
        false,
    ));
    let source_results: Vec<_> = messages
        .iter()
        .flat_map(|message| &message.blocks)
        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
        .cloned()
        .collect();
    // Deliberately malformed legacy history comes from stored bytes, rather
    // than asking the new writer to publish an unmatched tool result.
    let mut legacy: Value = serde_json::from_str(&session.to_json().unwrap().render()).unwrap();
    legacy["messages"] = Value::Array(
        messages
            .iter()
            .map(|message| {
                let mut value: Value = serde_json::from_str(&message.to_json().render()).unwrap();
                value.as_object_mut().unwrap().remove("history");
                value
            })
            .collect(),
    );
    fs::write(path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    (healthy_prefix, source_results, created_file)
}

fn assert_resumed_tool_requests(dump: &std::path::Path, target: &str) {
    let mut checked = 0;
    let mut switched_request = false;
    for entry in fs::read_dir(dump).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_name().to_string_lossy().contains("messages") {
            continue;
        }
        let body: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
        switched_request |= body["model"] == target;
        assert_pairs(&body);
        let messages = body["messages"].to_string();
        for marker in [
            "VALID-USER-RESULT",
            "VALID-TOOL-RESULT",
            "ORPHAN-RESULT-KEPT",
            "LATE-RESULT-KEPT",
            "FIRST-RESULT-KEPT",
            "DUPLICATE-RESULT-KEPT",
        ] {
            assert!(messages.contains(marker), "lost result: {marker}");
        }
        checked += 1;
    }
    assert!(checked >= 2, "both continued turns reached the provider");
    assert!(
        switched_request,
        "the selected model received the continued history"
    );
}

/// Build a real saved transcript without depending on model output ordering.
/// Reuse the same provider call ID in different assistant messages.
fn push_call(session: &mut Session, name: &str, input: &Value, result: &Value, offload: bool) {
    let id = "repeat";
    session
        .push_message(ConversationMessage::assistant(vec![
            ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input: input.to_string(),
                thought_signature: None,
            },
        ]))
        .unwrap();
    let result = result.to_string();
    let stored = if offload {
        let (_, size) = session.offload_tool_result(id, result.as_bytes()).unwrap();
        let key = session.tool_output_id(id);
        format!("<persisted-output bytes={size} id=\"{key}\">\nPreview only\n</persisted-output>")
    } else {
        result
    };
    session
        .push_message(ConversationMessage::tool_result(id, name, stored, false))
        .unwrap();
}

fn saved_tool_history(env: &TestEnv) -> std::path::PathBuf {
    use serde_json::json;
    let root = env.workspace_root();
    let path = root.join("receipts.jsonl");
    let mut saved = Session::new()
        .with_workspace_root(root)
        .with_persistence_path(&path);
    saved.push_user_text("Explore the repo").unwrap();
    for filename in ["src/中文.rs", "src/main.rs"] {
        push_call(
            &mut saved,
            "read_file",
            &json!({"path": filename}),
            &json!({"file":{"content":"READ_SOURCE_HIDDEN","totalLines":90,"startLine":4,"numLines":12}}),
            false,
        );
    }
    push_call(
        &mut saved,
        "grep_search",
        &json!({"pattern":"bind","path":"src","glob":"*.rs"}),
        &json!({"numMatches":12,"numFiles":2,"filenames":["src/lib.rs","src/event.rs"]}),
        false,
    );
    push_call(
        &mut saved,
        "bash",
        &json!({"description":"Verify workspace","command":"cargo test\nline2\nline3\nline4\nONLY_IN_COMMAND"}),
        &json!({"stdout":"first\nsecond\nthird\nONLY_IN_OUTPUT\n","exit_code":0}),
        true,
    );
    push_call(
        &mut saved,
        "bash",
        &json!({"command":"make test"}),
        &json!({"stdout":"Building\nRunning tests\nNOISY_MIDDLE\nPassed 79 tests\n","exit_code":0}),
        false,
    );
    push_call(
        &mut saved,
        "grep_search",
        &json!({"pattern":"older","path":"src/cache"}),
        &json!({"numFiles":1,"filenames":["src/cache/storage.rs"]}),
        false,
    );
    push_call(
        &mut saved,
        "bash",
        &json!({"command":"cargo check"}),
        &json!({"stdout":"NOISY\n".repeat(40),"stderr":"E1001: immediate diagnosis","returnCodeInterpretation":"exit_code:101"}),
        false,
    );
    saved
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "Inspection ready.".into(),
        }]))
        .unwrap();
    saved.save_to_path(&path).unwrap();
    path
}

fn seed_shell_layout(env: &TestEnv, path: &std::path::Path) {
    use serde_json::json;

    let mut saved = Session::new().with_workspace_root(env.workspace_root());
    saved.push_user_text("Check the workspace").unwrap();
    push_call(
        &mut saved,
        "bash",
        &json!({"description":"Inspect 仓库 changes","command":"git status --short"}),
        &json!({"stdout":"","exit_code":0}),
        false,
    );
    push_call(
        &mut saved,
        "bash",
        &json!({"description":"Find process","command":format!("pgrep -af {}", "long-name".repeat(12))}),
        &json!({"stdout":"PROCESS_LIST_END","exit_code":101}),
        false,
    );
    for (command, result) in [
        ("false", json!({"exit_code":1})),
        ("watch", json!({"backgroundTaskId":"T1"})),
    ] {
        push_call(
            &mut saved,
            "bash",
            &json!({"command":command}),
            &result,
            false,
        );
    }
    saved
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "Checks complete.".into(),
        }]))
        .unwrap();
    saved.save_to_path(path).unwrap();
}

/// A purpose and a single command can occupy two physical rows even when
/// there is no stdout. Keep both inside one frame, with no dangling header.
#[test]
fn empty_shell_result_uses_actual_title_width_for_the_frame() {
    use unicode_width::UnicodeWidthStr;

    let env = TestEnv::new_mock("tool-title-wrap");
    let path = env.workspace_root().join("title.jsonl");
    seed_shell_layout(&env, &path);
    let title = "Inspect 仓库 changes · Bash(git status --short)";
    let fits = u16::try_from(format!("✓ {title}").width()).unwrap();
    let mut success_color = None;
    for (width, no_color) in [(fits, ""), (fits - 1, ""), (fits - 1, "1")] {
        let mut cli = env.spawn_with_env_at_size(
            &["--resume", path.to_str().unwrap()],
            &[
                ("NO_COLOR", no_color),
                ("TERM", "xterm-256color"),
                ("COLORTERM", "truecolor"),
            ],
            50,
            width,
        );
        common::expect_input_line_cleared(&cli, env.timeout(), "replay ready");
        cli.render(|screen| {
            let raw = screen.raw();
            let rows: Vec<_> = raw.rows(0, raw.size().1).collect();
            let start = rows
                .iter()
                .position(|row| row.contains("Inspect 仓库"))
                .unwrap();
            if no_color.is_empty() {
                let cue = raw.cell(u16::try_from(start).unwrap(), 0).unwrap();
                let color = cue.fgcolor();
                assert_eq!(*success_color.get_or_insert(color), color, "{rows:?}");
            }
            if width == fits {
                assert_eq!(rows[start], format!("✓ {title}"), "{rows:?}");
                assert!(!rows[start + 1].starts_with('╰'), "{rows:?}");
            } else {
                let lead = if no_color.is_empty() {
                    "╭─ "
                } else {
                    "╭─ ✓ "
                };
                assert_eq!(
                    rows[start],
                    format!("{lead}Inspect 仓库 changes · Bash"),
                    "{rows:?}"
                );
                assert_eq!(rows[start + 1], "│ $ git status --short", "{rows:?}");
                assert_eq!(rows[start + 2], "╰─", "{rows:?}");
            }
            let failed = rows
                .iter()
                .position(|row| row.contains("Find process"))
                .unwrap();
            assert!(
                rows[failed].ends_with("Find process · Bash exit 101"),
                "{rows:?}"
            );
            assert!(rows[failed + 1].starts_with("│ $ pgrep -af "), "{rows:?}");
            assert!(rows[failed + 1].ends_with("… · Ctrl+O"), "{rows:?}");
            assert_eq!(rows[failed + 2], "│ PROCESS_LIST_END", "{rows:?}");
            assert_eq!(rows[failed + 3], "╰─", "{rows:?}");
            for label in ["✗ Bash(false) exit 1", "• Bash(watch) backgrounded (T1)"] {
                assert!(rows.iter().any(|line| line == label), "{rows:?}");
            }
        });
        cli.send("/exit\r").unwrap();
        assert_eq!(cli.expect_eof().unwrap(), 0);
    }
}

#[test]
fn inspect_resumed_calls_by_scope_without_a_visible_index() {
    let env = TestEnv::new_mock("tool-inspect");
    let path = saved_tool_history(&env);
    let mut cli = env.spawn_with_env_at_size(
        &["--resume", path.to_str().unwrap()],
        &[("PAGER", ""), ("NO_COLOR", "1")],
        80,
        110,
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "ready");
    let screen = cli.render(|screen| screen.raw().contents());
    for needle in [
        "Read src/中文.rs",
        "Read src/main.rs",
        "lines 4–15",
        "╭─ ✓ Grep(bind)",
        "in src",
        "glob *.rs",
        "src/lib.rs",
        "src/event.rs",
        "2 files read · 1 search · 12 matches",
        "Verify workspace",
        "Passed 79 tests",
        "src/cache/storage.rs",
        "╭─ ✗ Bash(cargo check) exit 101",
        "E1001: immediate diagnosis",
        "Ctrl+O",
    ] {
        assert!(screen.contains(needle), "missing {needle}: {screen}");
    }
    for hidden in [
        "ONLY_IN_COMMAND",
        "NOISY_MIDDLE",
        "READ_SOURCE_HIDDEN",
        "ONLY_IN_OUTPUT",
        "0 matches",
        "#26",
    ] {
        assert!(!screen.contains(hidden), "unexpected {hidden}: {screen}");
    }
    assert_eq!(
        screen.matches("files read").count(),
        1,
        "a shell ends the read group"
    );
    cli.send("/inspect workspace").unwrap();
    common::expect_input_line(&cli, "/inspect workspace", env.timeout(), "filter");
    cli.send("\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("Tool history") && s.contains("1 item  "),
        env.timeout(),
        "one matching command",
    );
    cli.send("\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("ONLY_IN_COMMAND") && s.contains("ONLY_IN_OUTPUT"),
        env.timeout(),
        "record and saved attachment",
    );
    cli.send("/inspect no-such-scope\r").unwrap();
    common::expect_screen(
        &cli,
        |s| s.contains("No matching completed tool calls"),
        env.timeout(),
        "no matches",
    );
    assert!(
        env.captured_message_bodies().is_empty(),
        "inspection must not prompt the model"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn count_search_and_read_stay_visible_in_one_live_group() {
    let env = TestEnv::new_mock("inspect-live");
    fs::write(
        env.workspace_root().join("fixture.txt"),
        "alpha parity line\nbeta line\ngamma parity line\n",
    )
    .unwrap();
    let mut cli = env.spawn_with_env_at_size(
        &["--permission-mode", "read-only"],
        &[("NO_COLOR", "1")],
        55,
        110,
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "ready");
    let marker = common::turn_status_marker(&cli);
    let prompt = env.prompt("Read and count matches", "multi_tool_turn_roundtrip");
    cli.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(&cli, &marker, env.timeout(), "both tools finished");
    let screen = cli.render(|s| s.raw().contents());
    let (tools, answer) = screen
        .split_once("multi-tool roundtrip complete")
        .unwrap_or_else(|| panic!("{screen}"));
    assert!(tools.contains("✓ Read fixture.txt"), "{screen}");
    assert!(tools.contains("✓ Grep(parity) in fixture.txt"), "{screen}");
    assert_eq!(
        tools.matches("1 file read · 1 search · 2 matches").count(),
        1,
        "{screen}"
    );
    assert!(!tools.contains("alpha parity line"), "{screen}");
    assert!(
        answer.contains("alpha parity line"),
        "model still received file content: {screen}"
    );
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}

#[test]
fn inspect_stored_output_before_an_active_turn_releases_the_session() {
    let env = TestEnv::new_mock("inspect-active");
    let path = saved_tool_history(&env);
    let gate = env.workspace_root().join("stream-release");
    fs::write(env.workspace_root().join("next.txt"), "next file").unwrap();
    let mut cli = env.spawn_with_env_at_size(
        &[
            "--resume",
            path.to_str().unwrap(),
            "--permission-mode",
            "read-only",
        ],
        &[("PAGER", ""), ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
        60,
        110,
    );
    common::expect_input_line_cleared(&cli, env.timeout(), "ready");
    let marker = common::turn_status_marker(&cli);
    let prompt = env.tool_batch_prompt(&serde_json::json!([{
        "id": "next-read", "name": "read_file", "input": {"path": "next.txt"},
        "stream_wait_for": gate, "stream_pause_at": "arguments"
    }]));
    cli.send(&format!("{prompt}\r")).unwrap();
    common::expect_screen(
        &cli,
        |_| gate.with_extension("ready").exists(),
        env.timeout(),
        "real turn is still streaming",
    );
    cli.send("/inspect workspace\r").unwrap();
    common::expect_screen(
        &cli,
        |screen| screen.contains("Tool history") && screen.contains("Verify workspace"),
        env.timeout(),
        "can inspect earlier calls while the engine owns the turn",
    );
    cli.send("\r").unwrap();
    common::expect_screen(
        &cli,
        |screen| screen.contains("ONLY_IN_OUTPUT"),
        env.timeout(),
        "the busy snapshot can read its own saved attachment",
    );
    fs::write(gate, "continue").unwrap();
    common::expect_turn_complete_after(&cli, &marker, env.timeout(), "original turn finishes");
    cli.send("/exit\r").unwrap();
    assert_eq!(cli.expect_eof().unwrap(), 0);
}
