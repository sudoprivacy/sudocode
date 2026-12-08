//! Inline prose, ordered history handoff, bounded source and input preservation.
mod common;

use common::TestEnv;
use pty_expect::PtySession;
use std::fmt::Write as _;
use std::time::Duration;

// The runner's system ConPTY input path loses non-BMP draft characters.
// The required native suite extends this draft with emoji on the pinned host.
const HANDOFF_DRAFT: &str = "draft界";

fn start(env: &TestEnv, cols: u16) -> PtySession {
    let session = env.spawn_with_env_at_size(
        &["--permission-mode", "read-only"],
        &[
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("COLORFGBG", "15;0"),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
        40,
        cols,
    );
    common::expect_screen(
        &session,
        |s| s.contains('❯'),
        Duration::from_mins(1),
        "prompt",
    );
    session
}

fn gated_prompt(env: &TestEnv, document: &str) -> String {
    common::terminal_host::prose_prompt(env, document, serde_json::json!({}))
}

fn streamable_document() -> String {
    // Legacy Windows hosts need the complete-block path for decomposed accents.
    // Keep all handoff assertions on eligible prose and test exact fallback
    // preservation separately, including the original decomposed code points.
    if cfg!(windows) {
        mock_anthropic_service::PROSE_PREVIEW_DOC.replace("e\u{301}", "é")
    } else {
        mock_anthropic_service::PROSE_PREVIEW_DOC.to_string()
    }
}

fn finish(session: &mut PtySession) {
    session.send("\x15/exit").unwrap();
    common::expect_input_line_with_wire_trace(
        session,
        "/exit",
        common::DEFAULT_TIMEOUT,
        "exit input",
    );
    session.send("\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

fn body_rows(session: &PtySession) -> Vec<(usize, String)> {
    session.render(|screen| {
        let rows: Vec<_> = screen.raw().rows(0, screen.raw().size().1).collect();
        let start = rows
            .iter()
            .position(|row| row.contains("ProseStart"))
            .unwrap();
        let end = (start..rows.len())
            .find(|&end| {
                rows[start..=end]
                    .concat()
                    .split_whitespace()
                    .collect::<String>()
                    .contains("ProseDone.")
            })
            .unwrap();
        rows.into_iter()
            .enumerate()
            .skip(start)
            .take(end - start + 1)
            .collect()
    })
}

fn expect_finalized_with_draft(session: &PtySession, marker: &str, draft: &str) {
    common::expect_screen_settled(
        session,
        |screen| {
            let status = common::turn_status_identity(screen);
            !status.is_empty() && status != marker && common::input_line_of(screen) == draft
        },
        common::DEFAULT_TIMEOUT,
        "finalized turn preserves its draft",
    );
}

#[test]
fn control_bearing_markdown_preserves_preview_history_and_draft() {
    for (cols, fenced) in [(120, false), (48, false), (120, true), (48, true)] {
        let env = TestEnv::new_mock("prose-source-controls");
        let mut session = start(&env, cols);
        let marker = common::turn_status_marker(&session);
        let document = "ProseStart before \x1b[2Jafter \x1b[31mControlToken\x1b[0m and **bold words**. ProseDone.";
        let document = if fenced {
            // Unknown syntax remains plain while exercising the open-fence cache.
            format!("```not-a-registered-language\n{document}")
        } else {
            document.to_string()
        };
        let prompt = common::terminal_host::prose_prompt(
            &env,
            &document,
            serde_json::json!({"chunk_chars": 1, "delay_ms": 2}),
        );
        session.send(&format!("{prompt}\r")).unwrap();
        common::expect_screen(
            &session,
            |screen| {
                screen.contains("ProseStart before after ControlToken")
                    && screen.contains("ProseDone.")
                    && env.workspace_root().join("prose-ready").exists()
            },
            common::DEFAULT_TIMEOUT,
            "split source controls do not erase or color the live preview",
        );
        session.send(HANDOFF_DRAFT).unwrap();
        common::expect_input_line(
            &session,
            HANDOFF_DRAFT,
            common::DEFAULT_TIMEOUT,
            "draft remains available during control-bearing prose",
        );
        let before = body_rows(&session);
        std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
        expect_finalized_with_draft(&session, &marker, HANDOFF_DRAFT);
        assert_eq!(
            before,
            body_rows(&session),
            "control decoding survives handoff"
        );
        session.render(|screen| {
            let raw = screen.raw();
            let (row, text) = raw
                .rows(0, raw.size().1)
                .enumerate()
                .find(|(_, text)| text.contains("ControlToken"))
                .expect("control-bearing token remains visible");
            let col = text.find("ControlToken").unwrap();
            let cell = raw
                .cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                .unwrap();
            assert_eq!(format!("{:?}", cell.fgcolor()), "Default");
            assert!(!cell.bold(), "source SGR must not replace Markdown styles");
        });
        finish(&mut session);
    }
}

#[test]
fn handoff_preserves_body_rows_and_draft_at_wide_and_narrow_widths() {
    for cols in [120, 48] {
        let env = TestEnv::new_mock("prose-handoff");
        let mut session = start(&env, cols);
        let marker = common::turn_status_marker(&session);
        session
            .send(&format!("{}\r", gated_prompt(&env, &streamable_document())))
            .unwrap();
        common::expect_screen(
            &session,
            |s| {
                s.split_whitespace()
                    .collect::<String>()
                    .contains("ProseDone.")
                    && env.workspace_root().join("prose-ready").exists()
            },
            common::DEFAULT_TIMEOUT,
            "complete source visible before EOF",
        );
        session.send(HANDOFF_DRAFT).unwrap();
        common::expect_input_line(
            &session,
            HANDOFF_DRAFT,
            common::DEFAULT_TIMEOUT,
            "draft during stream",
        );
        let before = body_rows(&session);
        std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
        expect_finalized_with_draft(&session, &marker, HANDOFF_DRAFT);
        let after = body_rows(&session);
        assert_eq!(
            before, after,
            "history handoff must retain physical body rows at {cols} columns"
        );
        session.render(|screen| assert_eq!(screen.contents().matches("ProseStart").count(), 1));
        common::expect_input_line(
            &session,
            HANDOFF_DRAFT,
            common::DEFAULT_TIMEOUT,
            "draft survives handoff",
        );
        finish(&mut session);
    }
}

#[test]
fn formatted_prose_and_list_items_preview_after_a_stable_paragraph() {
    let env = TestEnv::new_mock("prose-after-block");
    let mut session = start(&env, 120);
    let marker = common::turn_status_marker(&session);
    let document =
        "Stable paragraph.\n\n  **ProseStart** with ordinary text\n- first item\n- ProseDone.";
    session
        .send(&format!("{}\r", gated_prompt(&env, document)))
        .unwrap();
    common::expect_screen(
        &session,
        |s| {
            s.contains("Stable paragraph.")
                && s.contains("ProseDone.")
                && env.workspace_root().join("prose-ready").exists()
        },
        common::DEFAULT_TIMEOUT,
        "pending prose after a stable block remains live",
    );
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    common::expect_turn_complete_after(
        &session,
        &marker,
        common::DEFAULT_TIMEOUT,
        "second paragraph flush",
    );
    session.render(|screen| assert_eq!(screen.contents().matches("ProseStart").count(), 1));
    finish(&mut session);
}

/// The live canvas and history measure a multi-code-point cluster by the one
/// rule measured at startup, so prose with one previews live like any other.
/// Legacy Windows console hosts can still miscount such clusters, so there
/// the text waits for its complete block.
#[test]
fn grapheme_clusters_preview_live_except_on_legacy_windows_hosts() {
    let mut documents = vec![
        "WidthStart 👩🏽‍💻 ordinary words WidthDone".to_string(),
        "WidthStart ｶﾞﾊﾟtail ordinary words WidthDone".to_string(),
    ];
    if cfg!(windows) {
        documents.push(format!(
            "WidthStart 中文 e\u{301} {} WidthDone",
            "ordinary words ".repeat(14)
        ));
        documents.push(mock_anthropic_service::PROSE_PREVIEW_DOC.to_string());
    }
    for document in documents {
        let env = TestEnv::new_mock("prose-grapheme-cluster");
        let mut session = start(&env, 120);
        let marker = common::turn_status_marker(&session);
        let (start, end) = if document.starts_with("WidthStart") {
            ("WidthStart", "WidthDone")
        } else {
            ("ProseStart", "ProseDone.")
        };
        session
            .send(&format!("{}\r", gated_prompt(&env, &document)))
            .unwrap();
        if cfg!(windows) {
            let deadline = std::time::Instant::now() + common::DEFAULT_TIMEOUT;
            while !env.workspace_root().join("prose-ready").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(160));
            session.render(|screen| {
                assert!(!screen
                    .contents()
                    .split_whitespace()
                    .collect::<String>()
                    .contains(end));
            });
        } else {
            common::expect_screen(
                &session,
                |screen| {
                    screen.split_whitespace().collect::<String>().contains(end)
                        && env.workspace_root().join("prose-ready").exists()
                },
                common::DEFAULT_TIMEOUT,
                "prose with a grapheme cluster previews live",
            );
        }
        std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
        common::expect_turn_complete_after(
            &session,
            &marker,
            common::DEFAULT_TIMEOUT,
            "grapheme cluster prose flush",
        );
        let screen = session.render(common::screen_contents);
        let logical_text = screen.split_whitespace().collect::<String>();
        assert_eq!(screen.matches(start).count(), 1, "{screen}");
        // A legacy host may wrap inside a word; require every character
        // across physical row boundaries, without normalizing Unicode.
        assert!(
            logical_text.contains(end),
            "document={document:?}\n{screen}"
        );
        if document.starts_with("WidthStart") {
            assert!(
                logical_text.contains(&document.split_whitespace().collect::<String>()),
                "document={document:?}\n{screen}"
            );
        }
        finish(&mut session);
        assert_persisted_text(&env, &document);
    }
}

#[test]
fn cancel_commits_visible_partial_prose_once() {
    let env = TestEnv::new_mock("prose-cancel");
    let mut session = start(&env, 120);
    session
        .send(&format!("{}\r", gated_prompt(&env, &streamable_document())))
        .unwrap();
    common::expect_screen(
        &session,
        |s| {
            s.split_whitespace()
                .collect::<String>()
                .contains("ProseDone.")
        },
        common::DEFAULT_TIMEOUT,
        "visible partial response",
    );
    session.send("keep-draft").unwrap();
    common::expect_input_line(&session, "keep-draft", common::DEFAULT_TIMEOUT, "draft");
    session.send("\x1b").unwrap();
    common::expect_screen_settled(
        &session,
        |s| {
            s.split_whitespace()
                .collect::<String>()
                .contains("ProseDone.")
                && s.to_lowercase().contains("cancelled")
        },
        common::DEFAULT_TIMEOUT,
        "cancel commits visible prose",
    );
    session.render(|screen| assert_eq!(screen.contents().matches("ProseStart").count(), 1));
    // Esc keeps the unsent draft for both soft flush and hard cancellation.
    common::expect_input_line(
        &session,
        "keep-draft",
        common::DEFAULT_TIMEOUT,
        "cancel preserves the unsent draft",
    );
    session.send("\x15after-cancel").unwrap();
    common::expect_input_line(
        &session,
        "after-cancel",
        common::DEFAULT_TIMEOUT,
        "input usable after cancel",
    );
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    finish(&mut session);
}

#[test]
fn tiny_resize_keeps_input_and_complete_final_text() {
    let env = TestEnv::new_mock("prose-resize");
    let mut session = start(&env, 120);
    let marker = common::turn_status_marker(&session);
    session
        .send(&format!("{}\r", gated_prompt(&env, &streamable_document())))
        .unwrap();
    common::expect_screen(
        &session,
        |s| {
            s.split_whitespace()
                .collect::<String>()
                .contains("ProseDone.")
        },
        common::DEFAULT_TIMEOUT,
        "preview",
    );
    session.send("resize-draft").unwrap();
    common::expect_input_line(
        &session,
        "resize-draft",
        common::DEFAULT_TIMEOUT,
        "draft before resize",
    );
    let mut draft = "resize-draft".to_string();
    for ((rows, cols), suffix) in [(40, 60), (12, 40), (40, 120)]
        .into_iter()
        .zip(['a', 'b', 'c'])
    {
        session.resize(rows, cols).unwrap();
        // A new edit proves the resized input owner presented a fresh frame;
        // an unchanged draft can still be visible in the parser's old frame.
        session.send(&suffix.to_string()).unwrap();
        draft.push(suffix);
        common::expect_input_line(
            &session,
            &draft,
            common::DEFAULT_TIMEOUT,
            "input after resize",
        );
    }
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    expect_finalized_with_draft(&session, &marker, &draft);
    common::expect_screen(
        &session,
        |s| {
            s.split_whitespace()
                .collect::<String>()
                .contains("ProseDone.")
        },
        common::DEFAULT_TIMEOUT,
        "complete final text",
    );
    finish(&mut session);
}

#[test]
fn source_above_preview_limit_is_committed_completely() {
    for chunk_chars in [256, 20_000] {
        let env = TestEnv::new_mock("prose-cap");
        let mut session = start(&env, 120);
        let marker = common::turn_status_marker(&session);
        let document = format!("CapStart {} CapDone", "ordinary prose words ".repeat(600));
        let prompt = gated_prompt(&env, &document);
        let path = env.workspace_root().join("prose-control.json");
        let mut control: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        control["chunk_chars"] = serde_json::json!(chunk_chars);
        control["delay_ms"] = serde_json::json!(5);
        std::fs::write(path, serde_json::to_vec(&control).unwrap()).unwrap();
        session.send(&format!("{prompt}\r")).unwrap();
        let deadline = std::time::Instant::now() + common::DEFAULT_TIMEOUT;
        while !env.workspace_root().join("prose-ready").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        session.send("bounded-draft").unwrap();
        common::expect_input_line(
            &session,
            "bounded-draft",
            common::DEFAULT_TIMEOUT,
            "input with capped preview",
        );
        session.render(|screen| assert!(!screen.contents().contains("CapDone")));
        std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
        expect_finalized_with_draft(&session, &marker, "bounded-draft");
        common::expect_screen(
            &session,
            |s| s.contains("CapDone"),
            common::DEFAULT_TIMEOUT,
            "final tail above cap",
        );
        finish(&mut session);
        assert_persisted_text(&env, &document);
    }
}

fn assert_persisted_text(env: &TestEnv, document: &str) {
    // Inspect the actual persisted assistant message, not the echoed prompt.
    let sessions = env.workspace_root().join(".scode/sessions");
    let is_complete = walk_session_files(&sessions).into_iter().any(|entry| {
        runtime::Session::load_from_path(&entry).is_ok_and(|saved| {
            saved.messages().iter().any(|message| {
                message.blocks.iter().any(|block|
                    matches!(block, runtime::ContentBlock::Text { text } if text == document))
            })
        })
    });
    assert!(
        is_complete,
        "persisted session must retain the exact original text"
    );
}

fn walk_session_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walk_session_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                files.push(path);
            }
        }
    }
    files
}

#[test]
fn live_prose_is_visible_and_input_remains_usable() {
    let env = TestEnv::new("prose-live");
    let mut session = start(&env, 120);
    let marker = common::turn_status_marker(&session);
    let prompt = env.prompt("Reply with one ordinary paragraph of about 150 words beginning with LiveProseStart and ending with LiveProseDone. Do not use tools, lists, headings or code fences.", "prose_preview");
    session.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(
        &session,
        &marker,
        common::LIVE_TURN_BUDGET,
        "real or mock prose turn",
    );
    let last = if env.is_live() {
        "LiveProseDone"
    } else {
        "ProseDone"
    };
    common::expect_screen(
        &session,
        |s| {
            s.lines().any(|line| {
                line.starts_with("  ") && line.contains(last)
                    || line.starts_with("• ") && line.contains(last)
            })
        },
        common::LIVE_TURN_BUDGET,
        "complete body",
    );
    session.send("still-usable").unwrap();
    common::expect_input_line_with_wire_trace(
        &mut session,
        "still-usable",
        common::DEFAULT_TIMEOUT,
        "input after real prose turn",
    );
    finish(&mut session);
}

#[test]
#[ignore = "requires the pinned real terminal host; run explicitly for rendering acceptance"]
fn wide_grid_and_narrow_records_match_codex_snapshots() {
    let reference: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/codex_tables.json")).unwrap();
    for case in reference["cases"].as_array().unwrap() {
        let env = TestEnv::new_mock("codex-table-reference");
        let root = env.workspace_root();
        let document = format!(
            "{}\n\nTableSnapshotDone.",
            case["markdown"].as_str().unwrap()
        );
        let prompt = common::terminal_host::prose_prompt(
            &env,
            &document,
            serde_json::json!({
                "start_ready": root.join("table-start-ready"),
                "start_release": root.join("table-start-release"),
                "chunk_chars": document.chars().count(),
            }),
        );
        // vt100 truncates rows on resize. Use the same reflowing terminal and
        // completed-frame barrier as native prose acceptance instead.
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/terminal/prose.cjs");
        let output = common::terminal_host::run_script(
            &env,
            &["--auth", "api-key", "--model", "sonnet"],
            case["name"].as_str().unwrap(),
            serde_json::json!({
                "scenario": "table_snapshots",
                "cols": 100, "rows": 90, "prompt": prompt, "case": case,
                "timeoutMs": common::DEFAULT_TIMEOUT.as_millis(),
            }),
            &script,
        );
        common::terminal_host::assert_success(&output);
        assert_persisted_text(&env, &document);
    }
}

#[test]
#[ignore = "requires the pinned real terminal host; run explicitly for rendering acceptance"]
fn real_terminal_handoff_and_resize_preserve_native_history() {
    for (scenario, cols) in [
        ("prose_wide", 120),
        ("prose_narrow", 48),
        ("prose_resize", 120),
        ("prose_queued_resize", 120),
        ("prose_finish_resize", 120),
    ] {
        let env = TestEnv::new_mock(scenario);
        let prompt = gated_prompt(&env, &streamable_document());
        let mut args = vec![
            "--auth",
            "api-key",
            "--model",
            "sonnet",
            "--permission-mode",
            "read-only",
        ];
        let saved_path = env.workspace_root().join("saved.jsonl");
        if matches!(
            scenario,
            "prose_resize" | "prose_queued_resize" | "prose_finish_resize"
        ) {
            let mut saved = runtime::Session::new().with_workspace_root(env.workspace_root());
            saved.push_user_text("Saved conversation").unwrap();
            let mut body = String::new();
            for i in 0..70 {
                writeln!(body, "Earlier history line {i}").unwrap();
            }
            let mut message =
                runtime::ConversationMessage::assistant(vec![runtime::ContentBlock::Text {
                    text: body,
                }]);
            message.usage = Some(runtime::TokenUsage {
                output_tokens: 900,
                ..Default::default()
            });
            message.duration_ms = Some(1_000);
            saved.push_message(message).unwrap();
            saved.save_to_path(&saved_path).unwrap();
            args.extend(["--resume", saved_path.to_str().unwrap()]);
        }
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/terminal/prose.cjs");
        let output = common::terminal_host::run_script(
            &env,
            &args,
            scenario,
            serde_json::json!({
                "cols": cols, "rows": 40, "prompt": prompt,
                "draft": format!("{HANDOFF_DRAFT}👩🏽‍💻"),
            }),
            &script,
        );
        common::terminal_host::assert_success(&output);
    }
}

/// Prose wraps between words and hangs under its own text: a paragraph's rows
/// under the response text, a list item's under its first word, a quote's
/// under the quoted text. Only a word wider than a row is split. The live
/// preview already shows exactly the rows history keeps.
#[test]
fn prose_wraps_between_words_with_hanging_indents() {
    const WORDS: &str = "alpha bravo charlie delta foxtrot hotel india juliet kilo lima oscar papa quebec romeo sierra tango";
    const COLS: u16 = 48;
    let overlong = "0123456789".repeat(6);
    let document = format!(
        "ProseStart {WORDS} {WORDS}\n\n- {WORDS} {WORDS}\n\n> {WORDS} {WORDS}\n\nwide {overlong} ProseDone."
    );
    let env = TestEnv::new_mock("prose-word-wrap");
    let mut session = start(&env, COLS);
    let marker = common::turn_status_marker(&session);
    session
        .send(&format!("{}\r", gated_prompt(&env, &document)))
        .unwrap();
    common::expect_screen(
        &session,
        |s| {
            s.split_whitespace()
                .collect::<String>()
                .contains("ProseDone.")
                && env.workspace_root().join("prose-ready").exists()
        },
        common::DEFAULT_TIMEOUT,
        "complete source visible before EOF",
    );
    let before = body_rows(&session);
    std::fs::write(env.workspace_root().join("prose-release"), "release").unwrap();
    expect_finalized_with_draft(&session, &marker, "");
    // Compare what the rows show. ConPTY may write a row's blank tail as
    // spaces when it repaints the preview and leave it unwritten in history.
    let visible = |rows: Vec<(usize, String)>| -> Vec<String> {
        rows.into_iter()
            .map(|(_, row)| row.trim_end().to_string())
            .collect()
    };
    let rows = visible(body_rows(&session));
    assert_eq!(
        visible(before),
        rows,
        "the preview shows the rows history keeps"
    );
    let dump = rows.join("\n");
    let vocabulary: Vec<&str> = WORDS.split(' ').collect();
    for token in rows.iter().flat_map(|row| row.split_whitespace()) {
        assert!(
            vocabulary.contains(&token)
                || ["•", ">", "ProseStart", "wide", "ProseDone."].contains(&token)
                || (overlong.contains(token) && token.bytes().all(|b| b.is_ascii_digit())),
            "{token:?} is part of a word split across rows:\n{dump}"
        );
    }
    assert!(
        !rows.iter().any(|row| row.contains(&overlong)),
        "a word wider than a row is still split:\n{dump}"
    );
    for row in &rows {
        assert!(
            row.trim_end().chars().count() <= usize::from(COLS),
            "{dump}"
        );
    }
    // Each block's continuation rows start where its first row's text starts.
    for block in rows.split(|row| row.trim().is_empty()) {
        let Some((first, rest)) = block.split_first() else {
            continue;
        };
        if first.contains("wide") || rest.is_empty() {
            continue;
        }
        // Columns, not bytes: the `•` lead is one column wide.
        let text_col = first
            .chars()
            .position(|c| c.is_ascii_alphabetic())
            .expect("block text");
        for row in rest {
            assert_eq!(
                row.chars().position(|c| !c.is_whitespace()),
                Some(text_col),
                "continuation rows hang under the text:\n{dump}"
            );
        }
    }
    finish(&mut session);
}
