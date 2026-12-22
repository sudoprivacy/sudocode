//! Live and resumed transcript spacing through a real terminal and real tools.
mod common;

use common::TestEnv;
use pty_expect::PtySession;
use runtime::{ContentBlock, SessionStore};
use std::collections::{BTreeMap, BTreeSet};

fn start(env: &TestEnv, resume: bool, width: u16) -> PtySession {
    let mut args = vec!["--permission-mode", "danger-full-access"];
    if resume {
        args.push("--resume");
    }
    let mut sess = env.spawn_with_env(
        &args,
        &[
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(120, width).unwrap();
    common::expect_screen_settled(
        &sess,
        |screen| screen.contains("❯") && screen.contains("/help"),
        common::at_least(std::time::Duration::from_secs(30)),
        if resume {
            "resumed prompt"
        } else {
            "initial prompt"
        },
    );
    sess
}

fn finish(sess: &mut PtySession) {
    sess.send("/exit").unwrap();
    common::expect_input_line(sess, "/exit", common::DEFAULT_TIMEOUT, "exit input");
    sess.send("\r").unwrap();
    assert_eq!(sess.expect_eof().unwrap(), 0);
}

fn rows(sess: &PtySession) -> Vec<String> {
    sess.render(raw_rows)
}

fn raw_rows(screen: &pty_expect::Screen<'_>) -> Vec<String> {
    screen.raw().rows(0, screen.raw().size().1).collect()
}

fn position(rows: &[String], needle: &str) -> usize {
    rows.iter()
        .rposition(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("missing {needle}: {rows:#?}"))
}

fn assistant_position(rows: &[String], text: &str) -> usize {
    rows.iter()
        .rposition(|row| {
            let row = row.trim();
            row.strip_prefix("• ").unwrap_or(row) == text
        })
        .unwrap_or_else(|| panic!("missing assistant paragraph {text}: {rows:#?}"))
}

fn assert_gap(rows: &[String], before: usize, after: usize, blank_rows: usize) {
    assert!(before < after, "blocks out of order: {rows:#?}");
    assert_eq!(after - before - 1, blank_rows, "wrong gap: {rows:#?}");
    assert!(
        rows[before + 1..after]
            .iter()
            .all(|row| row.trim().is_empty()),
        "gap has content: {rows:#?}"
    );
}

fn expected_file_frames(env: &TestEnv) -> BTreeMap<&'static str, usize> {
    let store = SessionStore::from_cwd(env.workspace_root()).unwrap();
    let saved = store.load_session("latest").unwrap().session;
    let mut calls = BTreeMap::new();
    let mut successful = BTreeSet::new();
    for message in saved.messages() {
        for block in &message.blocks {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if matches!(name.as_str(), "Bash" | "bash") => {
                    let input: serde_json::Value = serde_json::from_str(input).unwrap();
                    let marker = match input["command"].as_str() {
                        Some("cat spacing-one.txt") => "ONE",
                        Some("cat spacing-two.txt") => "TWO",
                        _ => continue,
                    };
                    assert!(
                        calls.insert(id.as_str(), marker).is_none(),
                        "duplicate persisted tool ID"
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    output,
                    ..
                } => {
                    assert!(
                        !is_error,
                        "spacing workflow contains a failed tool result {tool_use_id}: {output}"
                    );
                    if let Some(marker) = calls.get(tool_use_id.as_str()) {
                        let result: serde_json::Value = serde_json::from_str(output).unwrap();
                        let stdout = result["stdout"]
                            .as_str()
                            .expect("Bash result must contain stdout");
                        assert!(
                            stdout
                                .replace("\r\n", "\n")
                                .contains(&format!("{marker}_START\n\n\n{marker}_END")),
                            "real command must return its file contents"
                        );
                        assert!(
                            successful.insert(tool_use_id.as_str()),
                            "duplicate persisted command result"
                        );
                    }
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        successful.len(),
        calls.len(),
        "every file command must finish successfully"
    );
    let mut expected = BTreeMap::new();
    for marker in calls.values() {
        *expected.entry(*marker).or_default() += 1;
    }
    assert!(
        expected.contains_key("ONE") && expected.contains_key("TWO"),
        "both real files must be read"
    );
    expected
}

fn assert_file_frames(sess: &PtySession, expected: &BTreeMap<&str, usize>, final_text: &str) {
    let rows = rows(sess);
    let intro = assistant_position(&rows, "Spacing intro.");
    let end = assistant_position(&rows, final_text);
    assert!(intro < end, "transcript out of order: {rows:#?}");
    let headers: Vec<_> = (intro + 1..end)
        .filter(|&row| rows[row].starts_with("╭─ Bash("))
        .collect();
    let caps: Vec<_> = (intro + 1..end)
        .filter(|&row| rows[row].trim() == "╰─")
        .collect();
    assert_eq!(
        headers.len(),
        expected.values().sum::<usize>(),
        "each persisted file command must have its own frame: {rows:#?}"
    );
    assert_eq!(
        caps.len(),
        headers.len(),
        "one completed frame per call: {rows:#?}"
    );
    for (index, &header) in headers.iter().enumerate() {
        let before = if index == 0 { intro } else { caps[index - 1] };
        // Live progress is transient and is absent from replay. Each visible
        // block still has one blank row around it.
        let progress: Vec<_> = (before + 1..header)
            .filter(|&row| rows[row].contains('⟳'))
            .collect();
        if let (Some(&first), Some(&last)) = (progress.first(), progress.last()) {
            assert_gap(&rows, before, first, 1);
            assert_gap(&rows, last, header, 1);
        } else {
            assert_gap(&rows, before, header, 1);
        }
    }
    assert_gap(&rows, *caps.last().unwrap(), end, 1);
    let mut shown = BTreeMap::new();
    for (&header, &cap) in headers.iter().zip(&caps) {
        let body = &rows[header + 1..cap];
        let markers: Vec<_> = ["ONE", "TWO"]
            .into_iter()
            .filter(|marker| {
                body.iter()
                    .any(|row| row.contains(&format!("{marker}_START")))
            })
            .collect();
        assert_eq!(
            markers.len(),
            1,
            "each frame must contain one file result: {rows:#?}"
        );
        let marker = markers[0];
        *shown.entry(marker).or_default() += 1;
        let first = header + 1 + position(body, &format!("{marker}_START"));
        let last = header + 1 + position(body, &format!("{marker}_END"));
        assert!(first < last, "log markers out of order: {rows:#?}");
        assert_eq!(last - first, 3, "log blank lines are content: {rows:#?}");
        assert!(rows[first + 1..last].iter().all(|row| row.trim() == "│"));
        let preamble = &rows[header + 1..first];
        if !preamble.is_empty() {
            // A model-supplied description can truncate even a short command's
            // title on a narrow terminal. Its command and separator are body
            // content; neither may introduce padding before the file output.
            assert_eq!(preamble.len(), 2, "unexpected tool body rows: {rows:#?}");
            assert_eq!(
                preamble[0].trim(),
                format!("│ $ cat spacing-{}.txt", marker.to_lowercase()),
                "a truncated title must reveal the actual command: {rows:#?}"
            );
            let rule = preamble[1]
                .trim()
                .strip_prefix("│ ")
                .unwrap_or_else(|| panic!("separator must stay inside its frame: {rows:#?}"));
            assert!(
                !rule.is_empty() && rule.chars().all(|ch| ch == '─'),
                "command/output separator must have no padding: {rows:#?}"
            );
        }
    }
    assert_eq!(
        &shown, expected,
        "rendered file frames must match the persisted commands"
    );
}

fn assert_transcript(sess: &PtySession, expected: &BTreeMap<&str, usize>) {
    assert_file_frames(sess, expected, "Spacing done.");
    let rows = rows(sess);
    let code_start = position(&rows, "CODE_START");
    let code_end = position(&rows, "CODE_END");
    assert!(
        assistant_position(&rows, "Spacing done.") < code_start,
        "the code block must be in the actual final answer: {rows:#?}"
    );
    assert_gap(&rows, code_start, code_end, 2);
}

fn transcript_visible(screen: &str) -> bool {
    // Wait for the blocks whose layout is asserted below. A model may omit an
    // unrelated trailing paragraph without changing the rendering contract.
    [
        "Spacing intro.",
        "ONE_START",
        "ONE_END",
        "TWO_START",
        "TWO_END",
        "Spacing done.",
        "CODE_START",
        "CODE_END",
    ]
    .into_iter()
    .all(|marker| screen.contains(marker))
}

fn roundtrip(width: u16) {
    let env = TestEnv::new("block-spacing");
    for (file, body) in [
        ("spacing-one.txt", "ONE_START\n\n\nONE_END\n"),
        ("spacing-two.txt", "TWO_START\n\n\nTWO_END\n"),
    ] {
        std::fs::write(env.workspace_root().join(file), body).unwrap();
    }
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"thinking":false}"#).unwrap();
    let mut sess = start(&env, false, width);
    let prompt = env.prompt(&format!("Read spacing-one.txt and spacing-two.txt now using two separate Bash tool calls: `cat spacing-one.txt` and `cat spacing-two.txt`. Give them the descriptions `Read first spacing file` and `Read second spacing file`, respectively. Immediately before calling the tools, emit the exact plain standalone paragraph `Spacing intro.` including its final period, then continue with the tool calls in the same turn. Do not end the turn after that paragraph. Do not combine commands and do not repeat the file contents in your answer. After both tools finish reply with exactly this Markdown, without an outer code fence:\n{}", mock_anthropic_service::SPACING_FINAL), "transcript_spacing");
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    let placeholder = format!(
        "[Pasted text #1 +{} lines]",
        prompt.chars().filter(|&ch| ch == '\n').count()
    );
    common::expect_screen_settled(
        &sess,
        |s| common::input_line_of(s) == placeholder,
        common::DEFAULT_TIMEOUT,
        "complete multiline prompt pasted",
    );
    let marker = common::turn_status_marker(&sess);
    sess.send("\r").unwrap();
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "spacing turn completed and input rearmed",
    );
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "completed spacing turn",
    );
    common::expect_screen_settled(
        &sess,
        transcript_visible,
        common::DEFAULT_TIMEOUT,
        "completed transcript",
    );
    let expected = expected_file_frames(&env);
    assert_transcript(&sess, &expected);
    finish(&mut sess);
    let mut resumed = start(&env, true, width);
    common::expect_screen_settled(
        &resumed,
        transcript_visible,
        common::DEFAULT_TIMEOUT,
        "replayed transcript",
    );
    assert_transcript(&resumed, &expected);
    finish(&mut resumed);

    // The final frame can look correct after the model first reads an unrelated
    // workspace and recovers. This fixture only asks for successful file reads
    // and successful commands; retain earlier tool failures in acceptance.
    let store = SessionStore::from_cwd(env.workspace_root()).unwrap();
    let saved = store.load_session("latest").unwrap().session;
    let results: Vec<_> = saved
        .messages()
        .iter()
        .flat_map(|message| &message.blocks)
        .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
        .collect();
    assert!(results.len() >= 2, "both real command results must persist");
    let failures: Vec<_> = results
        .into_iter()
        .filter(|block| matches!(block, ContentBlock::ToolResult { is_error: true, .. }))
        .collect();
    assert!(
        failures.is_empty(),
        "spacing workflow recovered after unexpected tool errors: {failures:#?}"
    );
}

#[test]
fn live_and_replay_share_block_spacing() {
    roundtrip(100);
}

#[test]
fn narrow_live_and_replay_keep_spacing_and_content() {
    roundtrip(52);
}

#[test]
fn wrapped_submitted_input_keeps_the_text_gutter_live_and_on_resume() {
    let env = TestEnv::new_mock("wrapped-input-history");
    let head = "a".repeat(50);
    let prompt = env.prompt(&format!("{head}WRAP_TAIL"), "single_turn_text");
    let mut sess = start(&env, false, 52);
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    common::expect_screen(
        &sess,
        |screen| screen.contains("WRAP_TAIL"),
        env.timeout(),
        "wrapped draft received",
    );
    let marker = common::turn_status_marker(&sess);
    sess.send("\r").unwrap();
    common::expect_turn_complete_after(&sess, &marker, env.timeout(), "the wrapped input ran");
    let assert_echo = |sess: &PtySession| {
        let rows = rows(sess);
        let first = position(&rows, &format!("❯ {head}"));
        assert!(
            rows[first + 1].starts_with("  WRAP_TAIL"),
            "wrapped input must stay under its first line: {rows:#?}"
        );
        let answer = assistant_position(&rows, "The answer is 4");
        assert_gap(&rows, first + 1, answer, 1);
    };
    assert_echo(&sess);
    finish(&mut sess);
    let mut resumed = start(&env, true, 52);
    assert_echo(&resumed);
    finish(&mut resumed);
}

#[test]
fn repeated_file_read_has_one_frame_per_saved_command() {
    let env = TestEnv::new_mock("repeated-file-spacing");
    for (file, body) in [
        ("spacing-one.txt", "ONE_START\n\n\nONE_END\n"),
        ("spacing-two.txt", "TWO_START\n\n\nTWO_END\n"),
    ] {
        std::fs::write(env.workspace_root().join(file), body).unwrap();
    }
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("settings.json"), r#"{"thinking":false}"#).unwrap();
    let gate = env.workspace_root().join("finish-file-batch");
    let batch = serde_json::json!([
        {"id":"spacing_one", "name":"bash", "input":{"command":"cat spacing-one.txt"}, "stream_text_prelude":"Spacing intro.\n\n"},
        {"id":"spacing_two", "name":"bash", "input":{"command":"cat spacing-two.txt"}, "stream_wait_for":gate},
        {"id":"spacing_one_again", "name":"bash", "input":{"command":"cat spacing-one.txt"}},
    ]);
    let prompt = env.prompt(
        &format!("Run these file reads. TOOL_BATCH:{batch}"),
        "tool_concurrency",
    );
    let mut sess = start(&env, false, 100);
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Pasted") || s.contains("TOOL_BATCH:"),
        common::DEFAULT_TIMEOUT,
        "file batch pasted",
    );
    let marker = common::turn_status_marker(&sess);
    sess.send("\r").unwrap();
    // Complete two real reads while the provider is paused. A postlude used as
    // an intro would now deterministically follow their frames.
    common::expect_screen(
        &sess,
        |screen| screen.contains("ONE_END") && screen.contains("TWO_END"),
        common::DEFAULT_TIMEOUT,
        "two file results render before the provider finishes its batch",
    );
    std::fs::write(gate, "continue").unwrap();
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "completed repeated file reads",
    );
    let final_text = "Concurrency batch done.";
    common::expect_screen_settled(
        &sess,
        |s| s.contains(final_text),
        common::DEFAULT_TIMEOUT,
        "completed file batch",
    );
    let expected = expected_file_frames(&env);
    assert_eq!(expected, BTreeMap::from([("ONE", 2), ("TWO", 1)]));
    assert_file_frames(&sess, &expected, final_text);
    finish(&mut sess);
    let mut resumed = start(&env, true, 100);
    common::expect_screen_settled(
        &resumed,
        |s| s.contains(final_text),
        common::DEFAULT_TIMEOUT,
        "replayed file batch",
    );
    assert_file_frames(&resumed, &expected, final_text);
    finish(&mut resumed);
}

fn assert_reasoning(sess: &PtySession) {
    let rows = rows(sess);
    let one = position(&rows, "Reasoning step one.");
    let two = position(&rows, "Reasoning step two continues the same line.");
    assert_gap(&rows, one, two, 0);
    assert_gap(
        &rows,
        two,
        position(&rows, "The answer follows the reasoning."),
        1,
    );
}

#[test]
fn split_reasoning_stays_contiguous_before_separated_answer() {
    let env = TestEnv::new_mock("reasoning-spacing");
    let mut sess = start(&env, false, 100);
    sess.send("PARITY_SCENARIO:thinking_then_text").unwrap();
    common::expect_input_line(
        &sess,
        "PARITY_SCENARIO:thinking_then_text",
        common::DEFAULT_TIMEOUT,
        "thinking prompt",
    );
    let marker = common::turn_status_marker(&sess);
    sess.send("\r").unwrap();
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::DEFAULT_TIMEOUT,
        "completed thinking turn",
    );
    common::expect_screen_settled(
        &sess,
        |s| s.contains("The answer follows the reasoning."),
        common::DEFAULT_TIMEOUT,
        "completed thinking",
    );
    assert_reasoning(&sess);
    finish(&mut sess);
    let mut resumed = start(&env, true, 100);
    common::expect_screen_settled(
        &resumed,
        |s| s.contains("The answer follows the reasoning."),
        common::DEFAULT_TIMEOUT,
        "replayed thinking",
    );
    assert_reasoning(&resumed);
    finish(&mut resumed);
}

/// Blank rows directly above the live area's first row: the edge between
/// history and the live area, which the live layout owns.
fn blank_rows_above(rows: &[String], first_live_row: usize) -> usize {
    rows[..first_live_row]
        .iter()
        .rev()
        .take_while(|row| row.trim().is_empty())
        .count()
}

#[test]
fn live_area_sits_one_blank_row_below_history() {
    let env = TestEnv::new_mock("live-area-edge");
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("NO_COLOR", "1"), ("TERM", "xterm-256color")],
    );
    sess.resize(40, 100).unwrap();
    common::expect_screen_settled(
        &sess,
        |screen| screen.contains("❯") && screen.contains("/help"),
        common::DEFAULT_TIMEOUT,
        "fresh prompt",
    );
    // Without colour the input box is drawn between two rules; the upper
    // rule is the live area's first row.
    let fresh = rows(&sess);
    let banner_end = position(&fresh, "╰");
    let upper_rule = banner_end
        + 1
        + fresh[banner_end + 1..]
            .iter()
            .position(|row| !row.is_empty() && row.trim_end().chars().all(|c| c == '─'))
            .unwrap_or_else(|| panic!("no input rule: {fresh:#?}"));
    assert_eq!(
        blank_rows_above(&fresh, upper_rule),
        1,
        "fresh start: {fresh:#?}"
    );
    assert_eq!(
        upper_rule - banner_end,
        2,
        "the live area follows the banner: {fresh:#?}"
    );

    let marker = common::turn_status_marker(&sess);
    let prompt = "Spin for a while +中文 +🚀";
    sess.send(&format!("{}\r", env.prompt(prompt, "spinner_activity")))
        .unwrap();
    // Running can paint the spinner before InputCommitted appends the echo.
    // Inspect both in one frame while the spinner is still animated.
    let (_, running) = common::expect_screen_rows_snapshot(
        &sess,
        |screen| screen.contains(prompt) && screen.contains("Working"),
        common::DEFAULT_TIMEOUT,
        "submitted prompt and spinner shown together",
        raw_rows,
    );
    let spinner = position(&running, "Working");
    assert_eq!(
        blank_rows_above(&running, spinner),
        1,
        "mid-turn: {running:#?}"
    );
    assert!(
        running[spinner - 2].contains(prompt),
        "mid-turn: {running:#?}"
    );
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "spinner turn completed",
    );
    let done = rows(&sess);
    let status = position(&done, "turn 1 ·");
    assert_eq!(
        blank_rows_above(&done, status),
        1,
        "after the turn: {done:#?}"
    );
    assert!(
        done[status - 2].contains("resumed"),
        "after the turn: {done:#?}"
    );
    finish(&mut sess);
}
