//! Terminal acceptance for shared column layout and structured styles.
mod common;
use common::render_measurement::{measure_keys, report_resources};

use std::time::{Duration, Instant};

use common::TestEnv;
use pty_expect::PtySession;
use unicode_width::UnicodeWidthStr;

/// The test's terminal (`pty-expect`'s screen) lays out each code point of an
/// emoji cluster, as VS Code's terminal does. scode asks the terminal for its
/// cursor to learn that on Unix, but never asks on Windows, where `ConPTY`
/// answers for the console host instead. There the environment names the
/// kind, or scode lays out `👩🏽‍💻` as 2 columns that this screen draws as 6.
fn terminal_hints<'a>(hints: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut hints = hints.to_vec();
    if cfg!(windows) {
        hints.push(("TERM_PROGRAM", "vscode"));
    }
    hints
}

fn start(env: &TestEnv, background: &str) -> PtySession {
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &terminal_hints(&[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", background),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ]),
    );
    sess.resize(60, 40).expect("resize");
    common::expect_input_line_cleared(&sess, env.timeout(), "layout input ready");
    sess
}

fn finish(sess: &mut PtySession) {
    sess.send("/exit").expect("exit text");
    common::expect_input_line(sess, "/exit", common::DEFAULT_TIMEOUT, "exit input");
    sess.send("\r").expect("submit exit");
    assert_eq!(sess.expect_eof().expect("exit"), 0);
}

fn reference_theme(background: &str) -> serde_json::Value {
    let mut reference: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/codex_styles.json")).unwrap();
    reference["variants"][if background == "0;15" {
        "light-truecolor"
    } else {
        "dark-truecolor"
    }]
    .take()
}

fn showcase(background: &str) {
    let variant = reference_theme(background);
    let env = TestEnv::new("unicode-layout");
    let mut sess = start(&env, background);
    // Live mode asks for the exact document too; both paths exercise the
    // production engine, Markdown renderer, inline history and terminal.
    let prompt = env.prompt(
        &format!(
            "Reply with exactly this Markdown, without an enclosing code fence:\n{}\n\n{}\n\nLists done.",
            mock_anthropic_service::UNICODE_SHOWCASE_DOC,
            mock_anthropic_service::LIST_WRAP_DOC
        ),
        "unicode_rendering_showcase",
    );
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~"))
        .expect("paste prompt");
    // Wait for paste consumption before Enter, including its collapsed preview.
    common::expect_screen(
        &sess,
        |s| {
            common::input_line_of(s)
                == format!("[Pasted text #1 +{} lines]", prompt.matches('\n').count())
        },
        common::DEFAULT_TIMEOUT,
        "prompt paste",
    );
    sess.send("\r").expect("submit");
    sess.set_default_timeout(if env.is_live() {
        common::LIVE_TURN_BUDGET
    } else {
        common::DEFAULT_TIMEOUT
    });
    // A live model may emit a thinking block before the requested text.
    sess.expect("•").expect("assistant response");
    sess.expect("CJK:").expect("CJK block after response start");
    sess.expect("👩🏽‍💻END")
        .expect("emoji cluster must not be split by a line break");
    common::expect_screen(
        &sess,
        |s| s.contains("Lists done.") && s.contains("ctx "),
        Duration::from_secs(90),
        "completed unicode turn",
    );
    sess.render(|screen| {
        let contents = screen.raw().contents();
        let rows: Vec<_> = screen.raw().rows(0, screen.raw().size().1).collect();
        let first = rows
            .iter()
            .rposition(|r| r.contains("CJK:"))
            .expect("response start");
        let prefix = if env.is_mock() { "• " } else { "  " };
        // In live mode thinking may own the initial bullet.
        assert!(
            rows[first] == format!("{prefix}CJK:{}", "界".repeat(17))
                || (env.is_live() && rows[first] == format!("• CJK:{}", "界".repeat(17)))
        );
        // ConPTY may fill unused columns with spaces. Keep the leading
        // margin and visible continuation text exact.
        assert_eq!(
            rows[first + 1].trim_end_matches(' '),
            format!("  {}", "界".repeat(13)),
            "wide continuation must retain its margin: {contents}"
        );
        let combining = rows
            .iter()
            .rposition(|r| r.contains("Combining:"))
            .expect("combining line");
        assert!(
            rows[combining + 1].starts_with("  e\u{301}END")
                || (env.is_live() && rows[combining + 1].starts_with("  éEND")),
            "combining sequence must stay attached: {contents}"
        );
        let value_columns =
            [("Key", "Value"), ("中文", "通过"), ("ASCII", "ok")].map(|(key, value)| {
                let row = rows[first..]
                    .iter()
                    .find(|row| row.contains(key) && row.contains(value))
                    .unwrap_or_else(|| panic!("missing table row {key}: {contents}"));
                row[..row.find(value).unwrap()].width()
            });
        assert!(
            value_columns.windows(2).all(|pair| pair[0] == pair[1]),
            "Codex table columns must align for CJK and ASCII: {value_columns:?}"
        );
        for (label, role) in [("LINK", "link"), ("CODE", "inline")] {
            let color = variant["styles"]
                [usize::try_from(variant["roles"][role].as_u64().unwrap()).unwrap()]["fg"]
                .as_str()
                .unwrap();
            let (row, text) = rows
                .iter()
                .enumerate()
                .rfind(|(_, r)| r.contains(label))
                .expect("styled label");
            let col = text[..text.find(label).unwrap()].width();
            let cell = screen
                .raw()
                .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                .unwrap();
            assert_eq!(format!("{:?}", cell.fgcolor()), color, "{label} color");
        }
    });
    assert_list_continuations(&sess, 2);
    finish(&mut sess);
}

fn assert_list_continuations(sess: &PtySession, margin: usize) {
    sess.render(|screen| {
        let cols = screen.raw().size().1;
        let rows: Vec<_> = screen.raw().rows(0, cols).collect();
        // ConPTY's move, not a row scode broke early: in the row above, the
        // cell ending in the ZWJ is followed by exactly as many blank cells
        // as the moved code point needs, so it would have filled the row.
        let moved_out_of_last_column = |row: usize, moved: &str| {
            let row = u16::try_from(row).unwrap();
            let cell = |col| screen.raw().cell(row, col);
            let Some(joined) = (0..cols)
                .rfind(|&col| cell(col).is_some_and(|cell| cell.contents().ends_with('\u{200d}')))
            else {
                return false;
            };
            let end = joined
                + if cell(joined).unwrap().is_wide() {
                    2
                } else {
                    1
                };
            usize::from(cols - end) == moved.width()
                && (end..cols)
                    .all(|col| cell(col).is_none_or(|cell| cell.contents().trim().is_empty()))
        };
        for (marker, content_col, expected) in [
            (
                "9. ListWrap:",
                5,
                "ListWrap: ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz界界界界👩🏽‍💻END",
            ),
            (
                "• NestedWrap:",
                7,
                "NestedWrap: ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyzEND",
            ),
            (
                "10. NextWrap:",
                6,
                "NextWrap: ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyzEND",
            ),
        ] {
            let start = rows
                .iter()
                .rposition(|row| row.contains(marker))
                .expect("list item");
            let label = marker.split_once(' ').unwrap().1;
            let label_start = rows[start].find(label).unwrap();
            assert_eq!(rows[start][..label_start].width(), content_col + margin);
            let mut text = rows[start][label_start..].to_string();
            let padding = " ".repeat(content_col + margin);
            let mut count = 0;
            for (index, row) in rows.iter().enumerate().skip(start + 1) {
                if text.ends_with("END") {
                    break;
                }
                // ConPTY never lets a code point joined by a ZWJ end in the
                // last column: it leaves that cell blank and draws the code
                // point at the start of the next row, whatever the program
                // wrote; plain output wraps the same way. Only that one code
                // point may start a continuation at column 0.
                if cfg!(windows)
                    && text.ends_with('\u{200d}')
                    && row.trim_end().chars().count() == 1
                    && moved_out_of_last_column(index - 1, row.trim_end())
                {
                    text.push_str(row.trim_end());
                    continue;
                }
                assert!(
                    row.starts_with(&padding),
                    "continuation aligned to content: {row:?} in {rows:?}"
                );
                text.push_str(row[padding.len()..].trim_end());
                count += 1;
            }
            assert!(count > 0, "exercise terminal wrapping");
            // Rows end between words, so a break drops the space it replaced:
            // compare the graphemes, not where the rows broke.
            let graphemes = |text: &str| text.split_whitespace().collect::<String>();
            assert_eq!(
                graphemes(&text),
                graphemes(expected),
                "styled list preserves every grapheme"
            );
        }
    });
}

#[test]
fn resumed_receipts_keep_commands_and_one_blank_separator() {
    resumed_card_layout(false);
}

#[test]
fn resumed_failure_keeps_the_purpose_command_and_error() {
    resumed_card_layout(true);
}

fn resumed_card_layout(is_error: bool) {
    use runtime::{ContentBlock, ConversationMessage, Session};
    let env = TestEnv::new_mock("resumed-card-layout");
    let mut saved = Session::new().with_workspace_root(env.workspace_root().to_path_buf());
    saved.push_user_text("Review layout").unwrap();
    let command = "printf 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'\necho COMMAND_END";
    saved
        .push_message(ConversationMessage::assistant(vec![
            ContentBlock::Text {
                text: format!("{}\n\nBefore tool.", mock_anthropic_service::LIST_WRAP_DOC),
            },
            ContentBlock::ToolUse {
                id: "layout-tool".into(),
                name: "bash".into(),
                input: serde_json::json!({"command":command,"description":"Inspect full input"})
                    .to_string(),
                thought_signature: None,
            },
        ]))
        .unwrap();
    saved
        .push_message(ConversationMessage::tool_result(
            "layout-tool",
            "bash",
            if is_error {
                "OUTPUT_END: command denied".into()
            } else {
                serde_json::json!({"stdout":"OUTPUT_END","stderr":""}).to_string()
            },
            is_error,
        ))
        .unwrap();
    saved
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "After tool.".into(),
        }]))
        .unwrap();
    let path = env.workspace_root().join("layout-session.jsonl");
    saved.save_to_path(&path).unwrap();
    let mut sess = env.spawn_with_env(
        &["--resume", path.to_str().unwrap()],
        &terminal_hints(&[
            ("NO_COLOR", ""),
            ("COLORFGBG", "15;0"),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ]),
    );
    sess.resize(80, 40).unwrap();
    sess.expect("❯").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("After tool."),
        common::DEFAULT_TIMEOUT,
        "replayed transcript",
    );
    // Replay draws through the live turn renderer, so answers keep the live
    // response margin: the same 2 columns the live layout test expects.
    assert_list_continuations(&sess, 2);
    sess.render(|screen| {
        let rows: Vec<_> = screen.raw().rows(0, screen.raw().size().1).collect();
        let marker = if is_error { "✗" } else { "✓" };
        let start = rows
            .iter()
            .position(|row| row.starts_with(&format!("  {marker} Inspect full input")))
            .unwrap();
        assert!(rows[start].contains("Bash"), "purpose and action: {rows:?}");
        assert!(
            rows[start + 1].starts_with("  │ $ printf"),
            "command starts immediately after title: {rows:?}"
        );
        let before = rows
            .iter()
            .position(|row| row.trim_start() == "Before tool.")
            .unwrap();
        assert_eq!(start, before + 2, "one blank row before action: {rows:?}");
        let end = rows
            .iter()
            .position(|row| row.contains("OUTPUT_END"))
            .unwrap();
        let after = rows
            .iter()
            .position(|row| row.trim_start() == "After tool.")
            .unwrap();
        assert_eq!(after, end + 2, "one blank row after evidence: {rows:?}");
        assert!(
            rows[start + 1..end]
                .iter()
                .all(|row| row.starts_with("  │ ")),
            "aligned evidence: {rows:?}"
        );
        assert!(rows[start + 1..end]
            .iter()
            .any(|line| line.contains("$ echo COMMAND_END")));
        assert!(
            rows[start + 1].ends_with('…')
                || rows[start + 1..end]
                    .iter()
                    .any(|line| line.contains("xyz'"))
        );
    });
    finish(&mut sess);
}

#[test]
fn unicode_columns_and_semantic_colors_dark() {
    showcase("15;0");
}

#[test]
fn unicode_columns_and_semantic_colors_light() {
    showcase("0;15");
}

#[test]
fn compact_read_keeps_input_and_reveals_source_on_demand() {
    let env = TestEnv::new_mock("inspect-read");
    std::fs::write(env.workspace_root().join("fixture.txt"), "X".repeat(160)).unwrap();
    let mut sess = start(&env, "15;0");
    let prompt = env.prompt("Read fixture.txt with the Read tool", "read_file_roundtrip");
    let marker = common::turn_status_marker(&sess);
    sess.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(&sess, &marker, env.timeout(), "read finished");
    let rows = sess.render(|s| s.raw().contents());
    assert!(rows.contains("✓ Read fixture.txt"), "{rows}");
    assert!(
        !rows
            .lines()
            .any(|line| line.starts_with("  │ ") && line.contains("XXXXX")),
        "{rows}"
    );
    sess.send("草稿draft").unwrap();
    common::expect_input_line(&sess, "草稿draft", env.timeout(), "draft");
    sess.send("\x0f").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Tool history") && s.contains("fixture.txt"),
        env.timeout(),
        "tool picker",
    );
    sess.send("\x1b").unwrap();
    common::expect_input_line(&sess, "草稿draft", env.timeout(), "draft after Escape");
    sess.send("\x0f").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Tool history"),
        env.timeout(),
        "reopen",
    );
    sess.send("fixture\r").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("totalLines") && s.contains("XXXXX"),
        env.timeout(),
        "unfolded read source",
    );
    common::expect_input_line(&sess, "草稿draft", env.timeout(), "draft after inspecting");
    sess.send("\x15").unwrap();
    common::expect_input_line_cleared(&sess, env.timeout(), "clear draft");
    finish(&mut sess);
}

/// Run explicitly against each immutable release binary, outside a busy build.
/// This measures key -> parsed terminal cell, not physical display latency.
#[test]
#[ignore = "manual release A/B measurement"]
fn release_render_input_measurement() {
    let env = TestEnv::new("render-measurement");
    let mut sess = start(&env, "15;0");
    sess.resize(40, 120).expect("benchmark size");
    measure_keys(&mut sess, "idle");
    report_resources("idle");
    let prompt = env.prompt("Say hello", "delayed_text");
    sess.send(&format!("{prompt}\r")).expect("busy turn");
    // Wait until the request is in flight before measuring typing beside it.
    common::expect_screen(
        &sess,
        |s| {
            common::input_line_of(s).is_empty()
                && (s.contains("Working...") || s.contains("Thinking..."))
        },
        common::DEFAULT_TIMEOUT,
        "submitted input while foreground request is active",
    );
    measure_keys(&mut sess, "request_in_flight");
    common::expect_screen(
        &sess,
        |s| s.contains("· turn 1"),
        Duration::from_secs(30),
        "first turn",
    );
    let started = Instant::now();
    for _ in 0..10 {
        let marker = common::turn_status_marker(&sess);
        let prompt = env.prompt(
            "Show a short Rust program in a code fence",
            "syntax_highlight_showcase",
        );
        sess.send(&format!("{prompt}\r")).expect("highlight turn");
        common::expect_turn_complete_after(
            &sess,
            &marker,
            Duration::from_secs(30),
            "highlight turn",
        );
    }
    println!(
        "RENDER_TURNS ten_highlight_turns_ms={:.3}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    report_resources("after_ten_highlights");
    measure_keys(&mut sess, "after_ten_highlights");
    finish(&mut sess);
}

#[test]
#[ignore = "manual release A/B measurement"]
fn release_pending_diff_measurement() {
    let env = TestEnv::new("diff-measurement");
    std::fs::write(
        env.workspace_root().join("colors.rs"),
        format!(
            "fn main() {{\n{}\n}}\n",
            mock_anthropic_service::CODEX_DIFF_OLD
        ),
    )
    .unwrap();
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    let hook = if cfg!(windows) {
        r#"if /I "%HOOK_TOOL_NAME%"=="edit_file" (for /L %i in (1,1,60) do @if not exist color-diff-release (ping -n 2 127.0.0.1 >nul))"#
    } else {
        r#"case "$HOOK_TOOL_NAME" in edit_file|Edit) while [ ! -f color-diff-release ]; do sleep 0.05; done;; esac"#
    };
    std::fs::write(
        config.join("settings.json"),
        serde_json::json!({"hooks":{"PreToolUse":[hook]}}).to_string(),
    )
    .unwrap();
    let started = Instant::now();
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", "15;0"),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(50, 120).unwrap();
    sess.expect("❯").unwrap();
    println!(
        "RENDER_STARTUP no_palette_reply_ms={:.3}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    let prompt = env.prompt(
        "Replace old_message with new_message in colors.rs and say Color diff done.",
        "codex_diff_showcase",
    );
    sess.send(&format!("{prompt}\r")).unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Editing colors.rs") && s.contains("NEW_MARKER"),
        common::LIVE_TURN_BUDGET,
        "pending diff",
    );
    report_resources("pending_diff_before_input");
    measure_keys(&mut sess, "pending_diff");
    report_resources("pending_diff_after_input");
    std::fs::write(env.workspace_root().join("color-diff-release"), "release").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Color diff done.") && s.contains("ctx "),
        common::LIVE_TURN_BUDGET,
        "edit finished",
    );
    finish(&mut sess);
}
