//! Compare real terminal cells with output from Codex's original highlighter.
//! e2e/codex-style/capture.py regenerates these fixtures from the pinned upstream
//! helpers, independently of scode's renderer. No Codex/ratatui dependency is required.
mod common;

use common::TestEnv;
use pty_expect::PtySession;
use serde_json::Value;

fn showcase(env: &TestEnv, background: &str, no_color: bool) -> PtySession {
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", background),
            ("NO_COLOR", if no_color { "1" } else { "" }),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(100, 110).expect("reference viewport");
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "prompt ready");
    let prompt = env.prompt(
        &format!(
            "Reply with exactly this Markdown, without wrapping the entire answer in a code fence:\n{}",
            mock_anthropic_service::CODEX_COLORS_SHOWCASE_DOC
        ),
        "codex_colors_showcase",
    );
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~"))
        .expect("paste prompt");
    common::expect_screen(
        &sess,
        |screen| {
            common::input_line_of(screen)
                == format!("[Pasted text #1 +{} lines]", prompt.matches('\n').count())
        },
        common::DEFAULT_TIMEOUT,
        "pasted input",
    );
    let marker = common::turn_status_marker(&sess);
    sess.send("\r").expect("submit");
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "completed reference turn",
    );
    common::expect_screen(
        &sess,
        |screen| screen.contains("Color reference done."),
        common::DEFAULT_TIMEOUT,
        "completed reference response",
    );
    sess
}

fn finish(sess: &mut PtySession) {
    sess.send("/exit").expect("type exit");
    common::expect_input_line(sess, "/exit", common::DEFAULT_TIMEOUT, "exit input");
    sess.send("\r").expect("exit");
    assert_eq!(sess.expect_eof().expect("clean exit"), 0);
}

fn assert_reference(light: bool, no_color: bool) {
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/codex_default_colors.json")).unwrap();
    let reference = &reference["themes"][usize::from(light)];
    let env = TestEnv::new("codex-colors");
    let mut sess = showcase(&env, if light { "0;15" } else { "15;0" }, no_color);
    sess.render(|screen| {
        let raw = screen.raw();
        let rows: Vec<_> = raw.rows(0, raw.size().1).collect();
        let inline_row = rows
            .iter()
            .rposition(|row| row.contains("Inline tokens: source ~/.zshrc and cc-sudo."))
            .expect("rendered inline code without literal Markdown backticks");
        let inline_col = rows[inline_row].find("source ~/.zshrc").unwrap();
        let cell = raw
            .cell(
                u16::try_from(inline_row).unwrap(),
                u16::try_from(inline_col).unwrap(),
            )
            .unwrap();
        assert_eq!(
            format!("{:?}", cell.fgcolor()),
            if no_color {
                "Default"
            } else {
                reference["inline_foreground"].as_str().unwrap()
            }
        );
        assert_eq!(format!("{:?}", cell.bgcolor()), "Default");
        let mut cursor = inline_row + 1;
        for sample in reference["samples"].as_array().unwrap() {
            for spans in sample["rows"].as_array().unwrap() {
                let spans = spans.as_array().unwrap();
                let expected: String = spans
                    .iter()
                    .map(|span| span["text"].as_str().unwrap())
                    .collect();
                let row = (cursor..rows.len())
                    .find(|&row| rows[row].ends_with(&expected))
                    .unwrap_or_else(|| {
                        panic!("missing source line {expected:?}: {}", raw.contents())
                    });
                cursor = row + 1;
                let mut col = rows[row].len() - expected.len();
                for span in spans {
                    for ch in span["text"].as_str().unwrap().chars() {
                        let cell = raw
                            .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                            .unwrap();
                        // ConPTY may coalesce foreground-only changes on blank
                        // cells. Compare every visible source character; spaces
                        // still participate in text, width and background checks.
                        if !ch.is_whitespace() {
                            assert_eq!(
                                format!("{:?}", cell.fgcolor()),
                                if no_color {
                                    "Default"
                                } else {
                                    span["foreground"].as_str().unwrap()
                                },
                                "{} row {row} col {col}: {expected}",
                                reference["theme"]
                            );
                        }
                        assert_eq!(
                            format!("{:?}", cell.bgcolor()),
                            "Default",
                            "code uses terminal background"
                        );
                        assert_eq!(cell.bold(), !no_color && span["bold"].as_bool().unwrap());
                        assert!(!cell.italic(), "syntax italics are suppressed like Codex");
                        assert!(
                            !cell.underline(),
                            "syntax underlines are suppressed like Codex"
                        );
                        col += 1;
                    }
                }
            }
        }
        let row = rows
            .iter()
            .rposition(|row| row.contains("Unhighlighted fallback stays plain."))
            .unwrap();
        let col = rows[row].find("Unhighlighted").unwrap();
        assert_eq!(
            format!(
                "{:?}",
                raw.cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                    .unwrap()
                    .fgcolor()
            ),
            "Default"
        );
    });
    finish(&mut sess);
}

#[test]
fn dark_default_matches_codex_reference() {
    assert_reference(false, false);
}

#[test]
fn light_default_matches_codex_reference() {
    assert_reference(true, false);
}

#[test]
fn no_color_preserves_code_without_theme_escapes() {
    assert_reference(false, true);
}

#[test]
fn provider_errors_use_regular_red_and_leave_the_next_draft_readable() {
    for (background, no_color) in [("15;0", false), ("0;15", false), ("15;0", true)] {
        let env = TestEnv::new_mock("semantic-provider-error");
        let mut sess = env.spawn_with_env(
            &["--permission-mode", "read-only"],
            &[
                ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
                ("COLORFGBG", background),
                ("NO_COLOR", if no_color { "1" } else { "" }),
                ("TERM", "xterm-256color"),
                ("COLORTERM", "truecolor"),
            ],
        );
        sess.resize(50, 120).unwrap();
        common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "ready for error");
        // The shared transport rejects a request without a fixture scenario
        // with a real, non-retryable HTTP 400. Exercise EngineEvent::Error.
        sess.send("Request without a parity scenario\r").unwrap();
        common::expect_screen_settled(
            &sess,
            |screen| screen.contains("missing parity scenario"),
            common::LIVE_TURN_BUDGET,
            "provider error is visible",
        );
        assert_cell(
            &sess,
            "missing parity scenario",
            if no_color { "Default" } else { "Idx(1)" },
            "Default",
        );
        sess.send("AfterErrorDraft").unwrap();
        common::expect_input_line(
            &sess,
            "AfterErrorDraft",
            common::DEFAULT_TIMEOUT,
            "type after error",
        );
        assert_draft(&sess, "AfterErrorDraft", background == "0;15", no_color);
        sess.send("\x15").unwrap();
        common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "clear draft");
        finish(&mut sess);
    }
}

fn colored_session(env: &TestEnv, light: bool) -> PtySession {
    env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", if light { "0;15" } else { "15;0" }),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    )
}

// The foreground test runner is not the startup terminal peer: it can be
// descheduled beyond the production probe window. Keep these real journeys in
// the pinned host gate, whose OSC handlers answer before foreground waits.
#[cfg(unix)]
#[test]
#[ignore = "requires the pinned real terminal peer; CI runs this target explicitly"]
fn palette_probe_preserves_early_keys_paste_and_ignores_late_replies() {
    run_palette_peer("early-input");
}

#[cfg(unix)]
#[test]
#[ignore = "requires the pinned real terminal peer; CI runs this target explicitly"]
fn detected_background_overrides_colorfgbg() {
    run_palette_peer("light-override");
}

#[cfg(unix)]
fn run_palette_peer(scenario: &str) {
    let env = TestEnv::new("palette-peer");
    let log_root = std::env::var_os("SCODE_TERMINAL_LOG_DIR")
        .map_or_else(|| env.workspace_root().join("terminal-logs"), Into::into)
        .join(format!("unix-palette-{scenario}"));
    let manifest = env.workspace_root().join("palette-terminal.json");
    let auth = if env.is_live() {
        std::env::var("SCODE_LIVE_AUTH_MODE").unwrap_or_else(|_| "proxy".into())
    } else {
        "api-key".into()
    };
    let model = if env.is_live() {
        common::live_model()
    } else {
        "sonnet".into()
    };
    let prompt = env.prompt(
        &format!(
            "Reply with exactly this Markdown:\n{}",
            mock_anthropic_service::CODEX_COLORS_SHOWCASE_DOC
        ),
        "codex_colors_showcase",
    );
    std::fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "binary": common::scode_bin(),
            "args": ["--auth", auth, "--model", model, "--permission-mode", "read-only"],
            "root": env.workspace_root(), "configHome": env.config_home(),
            "todos": env.workspace_root().join("todos.json"), "logRoot": log_root,
            "env": {"COLORFGBG": "15;0"}, "scenario": scenario, "prompt": prompt,
            "defaultTimeoutMs": common::DEFAULT_TIMEOUT.as_millis(),
            "turnTimeoutMs": common::LIVE_TURN_BUDGET.as_millis(),
        }))
        .unwrap(),
    )
    .unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unix_palette.cjs");
    let output = std::process::Command::new(
        std::env::var_os("SCODE_TERMINAL_HOST").unwrap_or_else(|| "node".into()),
    )
    .arg(script)
    .arg(manifest)
    .output()
    .expect("start real palette terminal peer");
    common::terminal_host::assert_success(&output);
    if env.is_mock() {
        assert_eq!(
            env.captured_message_count(),
            usize::from(scenario == "light-override"),
            "only the explicit showcase turn may reach the provider"
        );
    }
}

#[test]
fn unsupported_probe_keeps_typing_and_late_replies_separate() {
    let env = TestEnv::new("palette-fallback-input");
    let mut sess = colored_session(&env, false);
    sess.resize(40, 100).unwrap();
    sess.expect("❯")
        .expect("unsupported query falls back to a usable prompt");
    sess.send("\x1b]11;rgb:ffff/ffff/ffff\x07after").unwrap();
    common::expect_input_line(
        &sess,
        "after",
        common::DEFAULT_TIMEOUT,
        "late response is not input",
    );
    sess.send("\x1b]").unwrap();
    sess.send("typing").unwrap();
    common::expect_input_line(
        &sess,
        "aftertyping",
        common::DEFAULT_TIMEOUT,
        "Alt bracket does not swallow keys",
    );
    assert_eq!(
        common::input_line_of(&sess.render(common::screen_contents)).trim(),
        "aftertyping"
    );
    sess.send("\x15").unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "clear draft");
    finish(&mut sess);
}

/// A draft sits on the editor's shade in the theme's readable foreground, or
/// in the terminal's own colors where no shade is drawn.
fn assert_draft(sess: &PtySession, needle: &str, light: bool, no_color: bool) {
    if no_color {
        assert_cell(sess, needle, "Default", "Default");
        return;
    }
    let background = sess.render(|screen| {
        let raw = screen.raw();
        let row = raw
            .rows(0, raw.size().1)
            .enumerate()
            .filter(|(_, s)| s.contains(needle))
            .last()
            .unwrap_or_else(|| panic!("{needle}: {}", raw.contents()))
            .0;
        format!(
            "{:?}",
            raw.cell(u16::try_from(row).unwrap(), 0).unwrap().bgcolor()
        )
    });
    assert_ne!(background, "Default", "{needle} sits on the editor's shade");
    assert_cell(
        sess,
        needle,
        if light { "Idx(0)" } else { "Idx(15)" },
        &background,
    );
}

fn assert_cell(sess: &PtySession, needle: &str, foreground: &str, background: &str) {
    sess.render(|screen| {
        let raw = screen.raw();
        let (row, text) = raw
            .rows(0, raw.size().1)
            .enumerate()
            .filter(|(_, s)| s.contains(needle))
            .last()
            .unwrap_or_else(|| panic!("{needle}: {}", raw.contents()));
        let col = unicode_width::UnicodeWidthStr::width(&text[..text.find(needle).unwrap()]);
        let cell = raw
            .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
            .unwrap();
        assert_eq!(
            format!("{:?}", cell.fgcolor()),
            foreground,
            "{needle} foreground"
        );
        assert_eq!(
            format!("{:?}", cell.bgcolor()),
            background,
            "{needle} background"
        );
    });
}

fn assert_diff(sess: &PtySession, light: bool) {
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/codex_default_colors.json")).unwrap();
    let reference = &reference["themes"][usize::from(light)];
    let added_bg = if light {
        "Rgb(218, 251, 225)"
    } else {
        "Rgb(33, 58, 43)"
    };
    let removed_bg = if light {
        "Rgb(255, 235, 233)"
    } else {
        "Rgb(74, 34, 29)"
    };
    // The spinner intentionally never settles. Wait for the source cells, not
    // for the entire terminal to stop changing, including partial PTY writes.
    common::expect_screen(
        sess,
        |_| {
            sess.render(|screen| {
                let raw = screen.raw();
                let rows: Vec<_> = raw.rows(0, raw.size().1).collect();
                for (needle, foreground, background) in [
                    ("OLD_MARKER", "diff_removed_string", removed_bg),
                    ("NEW_MARKER", "diff_added_string", added_bg),
                ] {
                    let Some(row) = rows.iter().rposition(|s| s.contains(needle)) else {
                        return false;
                    };
                    let col = unicode_width::UnicodeWidthStr::width(
                        &rows[row][..rows[row].find(needle).unwrap()],
                    );
                    let Some(cell) =
                        raw.cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                    else {
                        return false;
                    };
                    if format!("{:?}", cell.fgcolor()) != reference[foreground].as_str().unwrap()
                        || format!("{:?}", cell.bgcolor()) != background
                    {
                        return false;
                    }
                }
                let row = rows.iter().rposition(|s| s.contains("NEW_MARKER")).unwrap() + 1;
                rows.get(row).is_some_and(|s| s.starts_with("│ "))
                    && [2, raw.size().1 - 3].into_iter().all(|col| {
                        raw.cell(u16::try_from(row).unwrap(), col)
                            .is_some_and(|cell| format!("{:?}", cell.bgcolor()) == added_bg)
                    })
            })
        },
        common::DEFAULT_TIMEOUT,
        "Codex diff foreground, fill and wrapped padding",
    );
}

fn diff_roundtrip(light: bool) {
    use mock_anthropic_service::{CODEX_DIFF_NEW, CODEX_DIFF_OLD};
    let env = TestEnv::new("codex-diff");
    let original = format!("fn main() {{\n{CODEX_DIFF_OLD}\n}}\n");
    std::fs::write(env.workspace_root().join("colors.rs"), &original).unwrap();
    // Hold the real tool at a user hook so the running preview can be
    // inspected and resized without racing an instant filesystem edit.
    seed_diff_reader_hook(&env);
    let mut sess = colored_session(&env, light);
    sess.resize(60, 100).unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "prompt ready");
    let prompt = env.prompt(&format!("First read colors.rs, then use edit_file to replace this exact line:\n{CODEX_DIFF_OLD}\nwith:\n{CODEX_DIFF_NEW}\nThen say Color diff done."), "codex_diff_showcase");
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    common::expect_screen(
        &sess,
        |screen| {
            common::input_line_of(screen)
                == format!("[Pasted text #1 +{} lines]", prompt.matches('\n').count())
        },
        common::DEFAULT_TIMEOUT,
        "edit prompt pasted",
    );
    sess.send("\r").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("Editing ") && s.contains("colors.rs") && s.contains("NEW_MARKER"),
        common::LIVE_TURN_BUDGET,
        "running diff",
    );
    assert_diff(&sess, light);
    sess.send("draft-copy-test").unwrap();
    common::expect_input_line(
        &sess,
        "draft-copy-test",
        common::DEFAULT_TIMEOUT,
        "input during colored preview",
    );
    assert_draft(&sess, "draft-copy-test", light, false);
    // Resize, input and async wakeups can share a native readiness batch.
    // Each key must appear without a second key waking a stalled reader.
    let mut draft = String::from("draft-copy-test");
    for (width, key) in [(94, "1"), (86, "2"), (100, "3")] {
        sess.resize(60, width).unwrap();
        sess.send(key).unwrap();
        draft.push_str(key);
        common::expect_input_line(
            &sess,
            &draft,
            common::DEFAULT_TIMEOUT,
            "input immediately after preview resize",
        );
    }
    sess.resize(60, 78).unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains("NEW_MARKER") && s.contains(&draft),
        common::DEFAULT_TIMEOUT,
        "reflowed preview",
    );
    assert_diff(&sess, light);
    sess.send("\x15").unwrap();
    common::expect_screen(
        &sess,
        |s| common::input_line_of(s).is_empty(),
        common::DEFAULT_TIMEOUT,
        "clear pending draft",
    );
    std::fs::write(env.workspace_root().join("color-diff-release"), "release").unwrap();
    common::expect_screen_settled(
        &sess,
        |s| s.contains("Color diff done.") && s.contains("ctx "),
        common::LIVE_TURN_BUDGET,
        "completed edit",
    );
    let output = sess
        .expect("Color diff done\\.")
        .expect("completed output bytes");
    assert!(!output.contains("\x1b[?1049h"), "native scrollback only");
    assert!(!output.contains("\x1b[3J"), "never purge scrollback");
    assert_eq!(
        std::fs::read_to_string(env.workspace_root().join("colors.rs")).unwrap(),
        original.replace(CODEX_DIFF_OLD, CODEX_DIFF_NEW)
    );
    assert_diff(&sess, light);
    // A source snippet copied from history must remain ordinary input text.
    sess.send("\x1b[200~source ~/.zshrc && cc-sudo\x1b[201~")
        .unwrap();
    common::expect_screen(
        &sess,
        |screen| common::input_line_of(screen) == "source ~/.zshrc && cc-sudo",
        common::DEFAULT_TIMEOUT,
        "paste source snippet",
    );
    assert_draft(&sess, "source ~/.zshrc && cc-sudo", light, false);
    sess.send("\x15").unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "clear pasted draft");
    finish(&mut sess);
}

#[test]
fn dark_diff_keeps_backgrounds_through_preview_resize_and_scrollback() {
    diff_roundtrip(false);
}

#[test]
fn light_diff_keeps_backgrounds_through_preview_resize_and_scrollback() {
    diff_roundtrip(true);
}

fn expect_bash_sample(sess: &PtySession, sample: &Value, prefix: &str, no_color: bool) {
    common::expect_screen(
        sess,
        |_| {
            sess.render(|screen| {
                let raw = screen.raw();
                let rows: Vec<_> = raw.rows(0, raw.size().1).collect();
                for spans in sample["rows"].as_array().unwrap() {
                    let spans = spans.as_array().unwrap();
                    let source: String = spans
                        .iter()
                        .map(|span| span["text"].as_str().unwrap())
                        .collect();
                    let needle = format!("{prefix}{source}");
                    let Some(row) = rows.iter().rposition(|s| s.contains(&needle)) else {
                        return false;
                    };
                    let start = rows[row].find(&needle).unwrap() + prefix.len();
                    let mut col = unicode_width::UnicodeWidthStr::width(&rows[row][..start]);
                    for span in spans {
                        for ch in span["text"].as_str().unwrap().chars() {
                            let cell = raw
                                .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                                .unwrap();
                            let foreground = if no_color {
                                "Default"
                            } else {
                                span["foreground"].as_str().unwrap()
                            };
                            if (!ch.is_whitespace()
                                && format!("{:?}", cell.fgcolor()) != foreground)
                                || format!("{:?}", cell.bgcolor()) != "Default"
                                || cell.bold() != (!no_color && span["bold"].as_bool().unwrap())
                                || cell.italic()
                                || cell.underline()
                            {
                                return false;
                            }
                            col += 1;
                        }
                    }
                }
                true
            })
        },
        common::DEFAULT_TIMEOUT,
        "Bash command cells match original Codex colors",
    );
}

/// Running cards retain an open frame. Completion replaces it with a
/// regular-weight status mark and aligned evidence, without a closing row.
fn expect_tool_border(sess: &PtySession, header: &str, foreground: &str, marker: &str) {
    common::expect_screen(
        sess,
        |_| {
            sess.render(|screen| {
                let raw = screen.raw();
                let rows: Vec<_> = raw.rows(0, raw.size().1).collect();
                let running = marker == "╎";
                let prefix = if running {
                    "╭─".to_string()
                } else {
                    format!("  {marker}")
                };
                let Some(start) = rows
                    .iter()
                    .rposition(|row| row.starts_with(&format!("{prefix} {header}")))
                else {
                    return false;
                };
                let end = if running {
                    let Some(end) =
                        (start + 1..rows.len()).find(|&row| rows[row].starts_with(marker))
                    else {
                        return false;
                    };
                    end
                } else {
                    let count = rows[start + 1..]
                        .iter()
                        .take_while(|line| line.starts_with("  │"))
                        .count();
                    if count == 0
                        || rows
                            .get(start + count + 1)
                            .is_some_and(|line| line.trim() == "╰─")
                    {
                        return false;
                    }
                    start + count
                };
                (start..=end).all(|row| {
                    let columns = if !running {
                        2..3
                    } else if row == start {
                        0..2
                    } else {
                        0..1
                    };
                    columns.into_iter().all(|col| {
                        let cell = raw.cell(u16::try_from(row).unwrap(), col).unwrap();
                        format!("{:?}", cell.fgcolor()) == foreground
                            && format!("{:?}", cell.bgcolor()) == "Default"
                            && !cell.bold()
                            && !cell.dim()
                    })
                })
            })
        },
        common::DEFAULT_TIMEOUT,
        "tool status color and aligned regular strokes",
    );
}

fn expect_completed_bash_borders(sess: &PtySession, light: bool, no_color: bool) {
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/codex_default_colors.json")).unwrap();
    let success = if no_color {
        "Default"
    } else {
        reference["themes"][usize::from(light)]["inline_foreground"]
            .as_str()
            .unwrap()
    };
    expect_tool_border(
        sess,
        &format!("Bash({})", mock_anthropic_service::CODEX_BASH_SINGLE),
        success,
        "✓",
    );
    expect_tool_border(sess, "Bash", success, "✓");
}

fn assert_running_title_resizes(sess: &mut PtySession, header: &str, light: bool, no_color: bool) {
    assert_cell(
        sess,
        "Bash(",
        if no_color {
            "Default"
        } else if light {
            "Rgb(28, 100, 200)"
        } else {
            "Rgb(99, 168, 248)"
        },
        "Default",
    );
    // A running title occupies exactly one row, and resizing can reveal the
    // original cached identity again without losing the user's draft.
    sess.resize(80, 28).unwrap();
    expect_single_row_bash_title(sess, |row| row.ends_with('…'), "single-row clipped title");
    sess.resize(80, 100).unwrap();
    expect_single_row_bash_title(
        sess,
        |row| row.contains(header),
        "full title restored on widening",
    );
}

fn expect_single_row_bash_title(
    sess: &PtySession,
    matches_title: impl Fn(&str) -> bool,
    context: &str,
) {
    common::expect_screen(
        sess,
        |_| {
            sess.render(|screen| {
                // contents() joins soft-wrapped rows. ConPTY may mark an
                // exact-width title as wrapped, even though its cap is on the
                // next physical row. Check the actual grid in one snapshot.
                let rows: Vec<_> = screen.raw().rows(0, screen.raw().size().1).collect();
                rows.windows(2).any(|pair| {
                    pair[0].starts_with("╭─ Bash(")
                        && matches_title(&pair[0])
                        && pair[1].trim() == "╎"
                })
            })
        },
        common::DEFAULT_TIMEOUT,
        context,
    );
}

fn bash_roundtrip(light: bool, no_color: bool) {
    use mock_anthropic_service::{CODEX_BASH_MULTI, CODEX_BASH_SINGLE};
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/codex_bash_colors.json")).unwrap();
    let samples = reference["themes"][usize::from(light)]["samples"]
        .as_array()
        .unwrap();
    assert_eq!(samples[0]["code"], CODEX_BASH_SINGLE);
    assert_eq!(samples[1]["code"], CODEX_BASH_MULTI);
    let env = TestEnv::new("codex-bash");
    let config = env.workspace_root().join(".nexus/sudocode");
    std::fs::create_dir_all(&config).unwrap();
    let hook = if cfg!(windows) {
        r#"if /I "%HOOK_TOOL_NAME%"=="bash" (for /L %i in (1,1,60) do @if not exist color-bash-release (ping -n 2 127.0.0.1 >nul))"#
    } else {
        r#"case "$HOOK_TOOL_NAME" in bash|Bash) while [ ! -f color-bash-release ]; do sleep 0.05; done;; esac"#
    };
    std::fs::write(
        config.join("settings.json"),
        serde_json::json!({"hooks":{"PreToolUse":[hook]}}).to_string(),
    )
    .unwrap();
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", if light { "0;15" } else { "15;0" }),
            ("NO_COLOR", if no_color { "1" } else { "" }),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(80, 100).unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "prompt ready");
    let prompt = env.prompt(
        &format!(
            "Run these two scripts with Bash, in separate calls and exactly as written. First:\n{CODEX_BASH_SINGLE}\nSecond:\n{CODEX_BASH_MULTI}\nThen say only Color bash done."
        ),
        "codex_bash_showcase",
    );
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    common::expect_screen(
        &sess,
        |screen| {
            common::input_line_of(screen)
                == format!("[Pasted text #1 +{} lines]", prompt.matches('\n').count())
        },
        common::DEFAULT_TIMEOUT,
        "Bash prompt pasted",
    );
    sess.send("\r").unwrap();
    common::expect_screen(
        &sess,
        |s| s.contains(&format!("Bash({CODEX_BASH_SINGLE})")),
        common::LIVE_TURN_BUDGET,
        "running Bash header",
    );
    expect_bash_sample(&sess, &samples[0], "Bash(", no_color);
    let header = format!("Bash({CODEX_BASH_SINGLE})");
    // The PreToolUse hook is holding this request before execution.
    let queued = if no_color {
        "Default"
    } else if light {
        "Rgb(118, 118, 118)"
    } else {
        "Rgb(158, 158, 158)"
    };
    expect_tool_border(&sess, &header, queued, "╎");
    assert_running_title_resizes(&mut sess, &header, light, no_color);
    sess.send("\x1b[200~draft '$HOME' && echo hi\x1b[201~")
        .unwrap();
    common::expect_screen(
        &sess,
        |screen| common::input_line_of(screen) == "draft '$HOME' && echo hi",
        common::DEFAULT_TIMEOUT,
        "paste beside highlighted running command",
    );
    assert_draft(&sess, "draft '$HOME' && echo hi", light, no_color);
    sess.resize(80, 78).unwrap();
    expect_bash_sample(&sess, &samples[0], "Bash(", no_color);
    expect_tool_border(&sess, &header, queued, "╎");
    sess.send("\x15").unwrap();
    common::expect_screen(
        &sess,
        |s| common::input_line_of(s).is_empty(),
        common::DEFAULT_TIMEOUT,
        "clear Bash draft while the spinner remains active",
    );
    std::fs::write(env.workspace_root().join("color-bash-release"), "release").unwrap();
    common::expect_screen_settled(
        &sess,
        |s| s.contains("Color bash done.") && s.contains("ctx "),
        common::LIVE_TURN_BUDGET,
        "completed Bash calls",
    );
    expect_bash_sample(&sess, &samples[0], "Bash(", no_color);
    expect_bash_sample(&sess, &samples[1], "│ $ ", no_color);
    expect_completed_bash_borders(&sess, light, no_color);
    // Actual process output stays plain; command styles cannot bleed into it.
    for output in ["CODEX_SHELL_OUTPUT", "MULTILINE", "CONTINUATION"] {
        assert_cell(&sess, output, "Default", "Default");
    }
    finish(&mut sess);
}

#[test]
fn dark_bash_commands_match_codex_in_preview_and_scrollback() {
    bash_roundtrip(false, false);
}

#[test]
fn light_bash_commands_match_codex_in_preview_and_scrollback() {
    bash_roundtrip(true, false);
}

#[test]
fn no_color_bash_commands_preserve_plain_source_and_output() {
    bash_roundtrip(false, true);
}

#[test]
fn denied_tool_has_a_red_failure_marker_and_evidence() {
    let env = TestEnv::new_mock("tool-border-denied");
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", "15;0"),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(60, 100).unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "prompt ready");
    sess.send("PARITY_SCENARIO:bash_stdout_roundtrip\r")
        .unwrap();
    common::expect_screen_settled(
        &sess,
        |s| s.contains("bash completed:") && s.contains("ctx ") && s.contains("Bash("),
        common::DEFAULT_TIMEOUT,
        "denied Bash result",
    );
    expect_tool_border(&sess, "Bash(printf 'alpha from bash')", "Idx(1)", "✗");
    finish(&mut sess);
}

// Complete hunks, blank context and ordinary +/- logs in a real Bash result.
const BASH_PATCH: &str = "+ ordinary before\ndiff --git a/sample.rs b/sample.rs\nindex abc123..def456 100644\n--- a/sample.rs\n+++ b/sample.rs\n@@ -1,2 +1,2 @@\n-let old = \"OLD_MARKER\";\n+let new = \"NEW_MARKER\";\n \n@@ -8 +8 @@\n-old_tail\n+new_tail\n+ ordinary after\n- ordinary after\n";

fn has_stdout(value: &Value, expected: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.get("stdout").and_then(Value::as_str) == Some(expected)
                || map.values().any(|v| has_stdout(v, expected))
        }
        Value::Array(values) => values.iter().any(|v| has_stdout(v, expected)),
        Value::String(text) => {
            serde_json::from_str::<Value>(text).is_ok_and(|v| has_stdout(&v, expected))
        }
        _ => false,
    }
}

fn bash_output_session(env: &TestEnv, output: &str, light: bool, no_color: bool) -> PtySession {
    std::fs::write(env.workspace_root().join("render-output.txt"), output).unwrap();
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", if light { "0;15" } else { "15;0" }),
            ("NO_COLOR", if no_color { "1" } else { "" }),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    sess.resize(60, 100).unwrap();
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "prompt ready");
    let prompt = env.prompt(
        "Bash: cat render-output.txt. Say only Render fixture done.",
        "bash_render_fixture",
    );
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~")).unwrap();
    common::expect_screen(
        &sess,
        |screen| common::input_line_of(screen) == prompt,
        common::DEFAULT_TIMEOUT,
        "Bash prompt pasted",
    );
    sess.send("\r").unwrap();
    common::expect_screen_settled(
        &sess,
        |s| s.contains("Render fixture done.") && s.contains("ctx "),
        if env.is_mock() {
            common::DEFAULT_TIMEOUT
        } else {
            common::LIVE_TURN_BUDGET
        },
        "Bash result complete",
    );
    if env.is_mock() {
        let bodies = env.captured_message_bodies();
        let final_request: Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
        let message_text = final_request["messages"].to_string();
        assert!(message_text.contains("tool_result"), "the real tool ran");
        // Renderer-generated SGR must never be written back into model history.
        if !output.contains('\x1b') {
            assert!(!message_text.contains("\\u001b"));
        }
        assert!(
            has_stdout(&final_request["messages"], output),
            "model receives the exact raw stdout"
        );
    }
    sess
}

fn bash_patch_roundtrip(light: bool, no_color: bool) {
    let env = TestEnv::new("bash-patch");
    let mut sess = bash_output_session(&env, BASH_PATCH, light, no_color);
    for needle in ["+ ordinary before", "+ ordinary after", "- ordinary after"] {
        assert_cell(&sess, needle, "Default", "Default");
    }
    let reference: Value =
        serde_json::from_str(include_str!("fixtures/codex_default_colors.json")).unwrap();
    let reference = &reference["themes"][usize::from(light)];
    for (needle, fg, bg) in [
        (
            "OLD_MARKER",
            "diff_removed_string",
            if light {
                "Rgb(255, 235, 233)"
            } else {
                "Rgb(74, 34, 29)"
            },
        ),
        (
            "NEW_MARKER",
            "diff_added_string",
            if light {
                "Rgb(218, 251, 225)"
            } else {
                "Rgb(33, 58, 43)"
            },
        ),
    ] {
        assert_cell(
            &sess,
            needle,
            if no_color {
                "Default"
            } else {
                reference[fg].as_str().unwrap()
            },
            if no_color { "Default" } else { bg },
        );
    }
    // A blank context row must count toward the first hunk, so the second
    // hunk and the ordinary log after its declared end are classified correctly.
    sess.render(|screen| {
        let raw = screen.raw();
        let (row, line) = raw
            .rows(0, raw.size().1)
            .enumerate()
            .find(|(_, s)| s.contains("+new_tail"))
            .unwrap();
        let col = unicode_width::UnicodeWidthStr::width(&line[..line.find("+new_tail").unwrap()]);
        let cell = raw
            .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
            .unwrap();
        assert_eq!(
            format!("{:?}", cell.bgcolor()),
            if no_color {
                "Default"
            } else if light {
                "Rgb(218, 251, 225)"
            } else {
                "Rgb(33, 58, 43)"
            }
        );
    });
    finish(&mut sess);
}

#[test]
fn dark_bash_diff_reuses_edit_palette_and_preserves_plain_logs() {
    bash_patch_roundtrip(false, false);
}
#[test]
fn light_bash_diff_reuses_edit_palette_and_preserves_plain_logs() {
    bash_patch_roundtrip(true, false);
}
#[test]
fn no_color_bash_diff_stays_plain() {
    bash_patch_roundtrip(false, true);
}

#[test]
fn bash_diff_preserves_native_ansi() {
    let env = TestEnv::new("bash-native-ansi");
    let output = format!("\x1b[36mNative cyan\x1b[0m\n{BASH_PATCH}");
    let mut sess = bash_output_session(&env, &output, false, false);
    assert_cell(&sess, "Native cyan", "Idx(6)", "Default");
    assert_cell(&sess, "NEW_MARKER", "Default", "Default");
    finish(&mut sess);
}

#[test]
fn bash_diff_handles_new_deleted_and_truncated_files() {
    let env = TestEnv::new("bash-patch-limits");
    let output = "--- /dev/null\n+++ b/added.txt\n@@ -0,0 +1 @@\n+ADDED_FILE\n--- a/deleted.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-DELETED_FILE\n\\ No newline at end of file\n--- a/long.txt\n+++ b/long.txt\n@@ -1,40 +1,40 @@\n-TRUNCATED_OLD\n+TRUNCATED_NEW\n context\n".to_string()+&" context\n".repeat(40);
    let mut sess = bash_output_session(&env, &output, false, false);
    for (needle, foreground, background) in [
        ("+ADDED_FILE", "Idx(2)", "Rgb(33, 58, 43)"),
        ("-DELETED_FILE", "Idx(1)", "Rgb(74, 34, 29)"),
        ("+TRUNCATED_NEW", "Idx(2)", "Rgb(33, 58, 43)"),
    ] {
        assert_cell(&sess, needle, foreground, background);
    }
    assert!(sess
        .render(|s| s.raw().contents())
        .contains("Ctrl+O details"));
    finish(&mut sess);
}

fn seed_diff_reader_hook(env: &TestEnv) {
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
}
