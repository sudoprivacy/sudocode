//! Background task discovery, inspection and control through the real terminal.
mod common;
#[path = "support/wire_requests.rs"]
mod wire_requests;

use common::TestEnv;
use pty_expect::PtySession;
use serde_json::{json, Value};
use std::{
    fmt::Write as _,
    fs,
    time::{Duration, Instant},
};

// A failed assertion can kill the PTY before normal session teardown. Release
// only this fixture's waits so a failed run cannot leave orphan shell loops.
struct ReleaseOnDrop(std::path::PathBuf);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for file in [
            "release",
            "release-one",
            "release-two",
            "ci-ready",
            "foreground-release",
            "history-fill-release",
        ] {
            let _ = fs::write(self.0.join(file), "released");
        }
    }
}
fn task_env(label: &str) -> (TestEnv, ReleaseOnDrop) {
    let env = TestEnv::new(label);
    let release = ReleaseOnDrop(env.workspace_root().to_path_buf());
    (env, release)
}

fn expect_stable_region<F>(
    session: &PtySession,
    budget: Duration,
    context: &str,
    region: F,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    common::expect_screen_rows_region_settled_snapshot(session, region, budget, context, |_| ()).0
}

fn expect_input_ready(session: &PtySession, budget: Duration, context: &str) {
    expect_stable_region(session, budget, context, |rows| {
        if !common::input_line_of(rows).is_empty() {
            return None;
        }
        rows.lines()
            .enumerate()
            .filter(|(_, line)| line.contains('\u{276f}'))
            .last()
            .map(|(index, line)| format!("{index}:{line}"))
    });
}

fn expect_parent_complete(session: &PtySession, before: &str) {
    common::expect_turn_complete_after(
        session,
        before,
        common::LIVE_TURN_BUDGET,
        "background launch turn completed",
    );
    expect_input_ready(session, common::DEFAULT_TIMEOUT, "parent returned to input");
}

fn spawn_for_calls(env: &TestEnv, calls: &[Value]) -> PtySession {
    spawn_for_calls_with_env(env, calls, &[])
}

fn spawn_for_calls_with_env(env: &TestEnv, calls: &[Value], extra: &[(&str, &str)]) -> PtySession {
    // The declared workflow is the source of truth for the offered tool pool.
    // A POSIX Bash fixture must not silently become a PowerShell task on Windows.
    let allowed = calls
        .iter()
        .map(|call| tools::canonicalize_tool_name(call["name"].as_str().unwrap()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(",");
    let mut vars = vec![("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")];
    vars.extend_from_slice(extra);
    env.spawn_with_env(
        &[
            "--permission-mode",
            "danger-full-access",
            "--allowedTools",
            &allowed,
        ],
        &vars,
    )
}

fn start(env: &TestEnv, calls: &[Value]) -> PtySession {
    start_with_env(env, calls, &[])
}

fn start_with_env(env: &TestEnv, calls: &[Value], extra: &[(&str, &str)]) -> PtySession {
    let mut session = spawn_for_calls_with_env(env, calls, extra);
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, Duration::from_secs(30), "ready");
    let before = common::turn_status_marker(&session);
    send_calls(env, &mut session, calls);
    if calls
        .iter()
        .all(|call| call["name"] == "Bash" && call["input"]["run_in_background"] == true)
    {
        // A footer proves a task exists, not that the launch turn has finished.
        // Keep question workflows interactive while their parent is pending.
        expect_parent_complete(&session, &before);
    }
    session
}

fn send_calls(env: &TestEnv, session: &mut PtySession, calls: &[Value]) {
    // JSON escapes bypass the Windows console's surrogate key-event path;
    // the tool still receives and emits the actual Unicode fixture text.
    let encoded = serde_json::to_string(calls).unwrap();
    let mut batch = String::with_capacity(encoded.len());
    for unit in encoded.encode_utf16() {
        match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii() => batch.push(char::from(byte)),
            _ => write!(batch, "\\u{unit:04x}").unwrap(),
        }
    }
    let prompt = if env.is_mock() {
        format!("PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{batch}")
    } else {
        format!("I am testing the background tasks UI and process cleanup in this disposable workspace. The shell commands use fixture release files: my PTY test harness creates these after inspecting output or closing the session, and cleans up the fixture jobs. Please issue these tool calls together in one message using the supplied inputs: {batch}. After they return, reply briefly and finish the turn. Do not poll background tasks, wait for them or issue extra tools.")
    };
    session
        .send(&format!("\x1b[200~{prompt}\x1b[201~"))
        .unwrap();
    common::expect_screen(
        session,
        |s| {
            let input = common::input_line_of(s);
            input.contains("Pasted")
                || input.contains("TOOL_BATCH:")
                || input.contains("I am testing")
        },
        common::DEFAULT_TIMEOUT,
        "input",
    );
    session.send("\r").unwrap();
}

fn assert_tools_dispatched_once(env: &TestEnv, expected: usize) {
    if !env.is_mock() {
        return;
    }
    let mut observed = 0;
    for body in env.captured_message_bodies() {
        let request: Value = serde_json::from_str(&body).unwrap();
        let blocks = wire_requests::request_tool_blocks(&request);
        let ids = blocks
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .map(|block| block["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids.len(),
            ids.iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            "a checkpoint must not replay tools completed earlier in this batch"
        );
        observed = observed.max(ids.len());
    }
    assert_eq!(
        observed, expected,
        "every requested task was dispatched once"
    );
}

fn shell(id: &str, command: &str, description: &str) -> Value {
    json!({"id":id,"name":"Bash","input":{"command":command,"description":description,"run_in_background":true}})
}

/// The full-output path in the open details of a task whose output shows `text`.
fn details_log_path(session: &PtySession, text: &str) -> String {
    // The output rows and the full-output path render in one frame, but a
    // screen read under load can land before the frame is completely written.
    let full_output = |view: &str| {
        let (_, panel) = task_panel(view)?;
        panel
            .lines()
            .find_map(|line| line.trim().strip_prefix("Full output: "))
            .filter(|path| {
                std::path::Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext == "log")
            })
            .map(str::to_string)
    };
    let view = common::expect_screen_rows(
        session,
        |view| {
            task_panel(view).is_some_and(|(_, panel)| panel.contains(text))
                && full_output(view).is_some()
        },
        Duration::from_secs(90),
        "task details with the full output path",
    );
    full_output(&view).unwrap()
}

fn screen(session: &PtySession, text: &str) -> String {
    screen_with_budget(session, text, Duration::from_secs(90))
}

fn screen_with_budget(session: &PtySession, text: &str, budget: Duration) -> String {
    common::expect_screen_rows(
        session,
        |s| task_panel(s).map_or(s, |(_, panel)| panel).contains(text),
        budget,
        text,
    )
}

fn open(session: &mut PtySession) {
    session.send("\x1b[B").unwrap();
    screen(session, "Enter to view");
    session.send("\r").unwrap();
    screen(session, "Enter details");
    session.send("\r").unwrap();
    screen(session, "Esc task list");
}

fn close(mut session: PtySession) {
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "back at input");
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

/// Locate the task panel inside the existing live input/footer boundary.
/// Keep its physical row offset for assertions against the same raw snapshot.
fn task_panel(view: &str) -> Option<(usize, &str)> {
    let rows = view.lines().collect::<Vec<_>>();
    let live = common::input_and_footer_row_range(&rows)?;
    let top = live.start
        + rows[live].iter().position(|row| {
            matches!(
                row.trim_start_matches('─').trim(),
                "Background tasks" | "Subagents"
            )
        })?;
    let offset = view.split_inclusive('\n').take(top).map(str::len).sum();
    Some((top, &view[offset..]))
}

fn detail_frame_rows(view: &str) -> Option<(usize, usize)> {
    let (first_row, panel) = task_panel(view)?;
    let mut rows = panel.lines().enumerate();
    let (top, header) = rows.find(|(_, row)| row.contains("╭─ Output tail"))?;
    let (bottom, footer) = rows.find(|(_, row)| row.contains('╰'))?;
    (header.contains('╮') && footer.contains('╯')).then_some((first_row + top, first_row + bottom))
}

fn detail_frame_region(view: &str) -> Option<String> {
    let rows = view.lines().collect::<Vec<_>>();
    let (top, bottom) = detail_frame_rows(view)?;
    Some(format!("{top}:{}", rows[top..=bottom].join("\n")))
}

fn detail_command_region(view: &str, marker: &str) -> Option<String> {
    let (first_row, panel) = task_panel(view)?;
    let rows = panel.lines().collect::<Vec<_>>();
    let top = rows
        .iter()
        .position(|row| row.trim_start().starts_with("Command:"))?;
    let bottom = rows
        .iter()
        .enumerate()
        .skip(top + 1)
        .find(|(_, row)| row.contains("╭─ Output tail"))?
        .0;
    let command = rows[top..bottom].join("\n");
    command
        .lines()
        .map(str::trim)
        .collect::<String>()
        .contains(marker)
        .then(|| format!("{}:{command}", first_row + top))
}

fn assert_detail_frame(session: &PtySession, border_color: &str) {
    // The wait and cell assertions must inspect the same completed frame,
    // even if another repaint starts immediately after the wait succeeds.
    let (view, raw) = common::expect_screen_rows_region_settled_snapshot(
        session,
        detail_frame_region,
        common::DEFAULT_TIMEOUT,
        "output frame rows and corners are stable",
        |screen| screen.raw().clone(),
    );
    let rows = raw.rows(0, raw.size().1).collect::<Vec<_>>();
    let (top, bottom) = detail_frame_rows(&view).unwrap();
    let column = |row: usize, glyph: &str| {
        (0..raw.size().1)
            .find(|col| {
                raw.cell(u16::try_from(row).unwrap(), *col)
                    .is_some_and(|cell| cell.contents() == glyph)
            })
            .unwrap_or_else(|| {
                let cells = (0..raw.size().1)
                    .filter_map(|col| raw.cell(u16::try_from(row).unwrap(), col))
                    .map(|cell| cell.contents().to_string())
                    .collect::<Vec<_>>();
                panic!("no {glyph} cell in frame row {row}; cells={cells:?}; rows={rows:?}")
            })
    };
    let left = column(top, "╭");
    let right = column(top, "╮");
    for row in top..=bottom {
        let (a, b) = if row == top {
            ("╭", "╮")
        } else if row == bottom {
            ("╰", "╯")
        } else {
            ("│", "│")
        };
        for (col, glyph) in [(left, a), (right, b)] {
            let cell = raw.cell(u16::try_from(row).unwrap(), col).unwrap();
            assert_eq!(
                cell.contents(),
                glyph,
                "aligned border at {row}:{col}; rows={rows:?}"
            );
            assert_eq!(format!("{:?}", cell.fgcolor()), border_color);
            assert!(
                !cell.bold() && !cell.dim(),
                "output style cannot change border weight"
            );
        }
    }
}

#[test]
fn background_shell_footer_and_details_keep_output_after_parent_finishes() {
    let (env, _release) = task_env("background-shell-details");
    let mut session = start(&env, &[shell("background", "echo LIVE_STDOUT; echo LIVE_STDERR >&2; while [ ! -f release ]; do sleep 0.1; done; echo FINAL_STDOUT", "Inspect background shell")]);
    let footer = screen(&session, "1 terminal");
    assert!(
        !footer.contains("↓ to view"),
        "idle task summary hides its navigation hint"
    );
    assert!(
        footer
            .lines()
            .any(|line| line.contains("danger-full-access") && line.contains("1 terminal")),
        "share one footer row:\n{footer}"
    );
    open(&mut session);
    screen(&session, "  LIVE_STDOUT");
    screen(&session, "  LIVE_STDERR");
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    screen(&session, "  FINAL_STDOUT");
    screen(&session, "exit 0");
    close(session);
}

fn assert_background_activity(session: &PtySession, view: &str, background: &str, no_color: bool) {
    let status = |view: &str| {
        view.lines()
            .find(|line| line.contains("1 task still running · turn "))
            .unwrap()
            .to_string()
    };
    let first = status(view);
    let logo: String = first.chars().take(4).collect();
    assert!(logo
        .chars()
        .all(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch)));
    let (changed, raw) = common::expect_screen_rows_snapshot(
        session,
        |view| {
            view.lines().any(|line| {
                line.contains("1 task still running · turn ") && !line.starts_with(&logo)
            })
        },
        common::DEFAULT_TIMEOUT,
        "background logo animates after the foreground finishes",
        |screen| screen.raw().clone(),
    );
    assert_eq!(
        first.chars().skip(4).collect::<String>(),
        status(&changed).chars().skip(4).collect::<String>(),
        "only the fixed-width icon changes; the task conclusion and turn stay still"
    );
    let (row, line) = raw
        .rows(0, raw.size().1)
        .enumerate()
        .find(|(_, line)| line.contains("1 task still running · turn "))
        .unwrap();
    let activity = brand_color(background, no_color);
    let metadata = if no_color {
        "Default"
    } else if background == "0;15" {
        "Rgb(118, 118, 118)"
    } else {
        "Rgb(158, 158, 158)"
    };
    // ConPTY may retain the preceding style on invisible separator spaces.
    // Assert every visible metadata glyph, including the separator itself.
    let metadata_start = line.find("· turn ").unwrap();
    let metadata_cells = line[metadata_start..]
        .char_indices()
        .filter(|(_, ch)| !ch.is_whitespace())
        .map(|(offset, _)| {
            (
                unicode_width::UnicodeWidthStr::width(&line[..metadata_start + offset]),
                metadata,
            )
        });
    for (column, color) in [(0, activity), (5, activity)]
        .into_iter()
        .chain(metadata_cells)
    {
        let cell = raw
            .cell(row.try_into().unwrap(), column.try_into().unwrap())
            .unwrap();
        assert_eq!(
            format!("{:?}", cell.fgcolor()),
            color,
            "status cell at row {row}, column {column}: {:?}; line {line:?}; nearby cells {:?}",
            cell.contents(),
            (column.saturating_sub(3)..(column + 20).min(usize::from(raw.size().1)))
                .map(|column| {
                    let cell = raw
                        .cell(row.try_into().unwrap(), column.try_into().unwrap())
                        .unwrap();
                    (column, cell.contents(), format!("{:?}", cell.fgcolor()))
                })
                .collect::<Vec<_>>()
        );
        assert!(
            !cell.dim() && !cell.bold(),
            "theme spans have normal font weight"
        );
    }
}

/// The theme's brand accent as the PTY reports it, per `COLORFGBG` background.
fn brand_color(background: &str, no_color: bool) -> &'static str {
    if no_color {
        "Default"
    } else if background == "0;15" {
        "Rgb(148, 93, 5)"
    } else {
        "Rgb(245, 158, 11)"
    }
}

/// A running task's status in the list wears the same accent as the status row.
fn assert_running_row_color(session: &PtySession, background: &str, no_color: bool) {
    let raw = session.render(|screen| screen.raw().clone());
    let (row, line) = raw
        .rows(0, raw.size().1)
        .enumerate()
        .find(|(_, line)| line.contains(" · terminal · running"))
        .expect("the running task is listed");
    let start =
        unicode_width::UnicodeWidthStr::width(&line[..line.find(" · running").unwrap()]) + 3;
    for column in start..start + "running".len() {
        let cell = raw
            .cell(row.try_into().unwrap(), column.try_into().unwrap())
            .unwrap();
        assert_eq!(
            format!("{:?}", cell.fgcolor()),
            brand_color(background, no_color),
            "running status cell {column} ({:?}) in {line:?}",
            cell.contents(),
        );
    }
}

fn background_status_theme(background: &str, no_color: bool) {
    let (env, _release) = task_env("background-status-conclusion");
    let mut session = start_with_env(
        &env,
        &[shell(
            "status",
            r"while [ ! -f release ]; do sleep 0.1; done; printf '\033[1;32mSTATUS_RESULT_READY\033[0m\n'",
            "Status conclusion fixture",
        )],
        &[
            ("COLORFGBG", background),
            ("NO_COLOR", if no_color { "1" } else { "" }),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    let view = expect_stable_region(
        &session,
        common::LIVE_TURN_BUDGET,
        "foreground conclusion and task footer have distinct content",
        |view| {
            let (status_row, status) = view.lines().enumerate().find(|(_, line)| {
                line.contains("1 task still running · turn ")
                    && line.trim_end().ends_with(" finished")
            })?;
            let (footer_row, footer) = view.lines().enumerate().find(|(_, line)| {
                line.contains("danger-full-access") && line.contains("1 terminal")
            })?;
            // The next assertion proves the first four icon cells animate.
            let metadata = status.chars().skip(4).collect::<String>();
            Some(format!("{status_row}:{metadata}\n{footer_row}:{footer}"))
        },
    );
    assert_background_activity(&session, &view, background, no_color);
    open(&mut session);
    let running = screen(&session, "╭─ Output");
    assert!(
        running.contains("Waiting for output…") || running.contains("Output tail · rows"),
        "running detail shows its empty state or login-profile output: {running}"
    );
    screen(&session, "k stop");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    assert_running_row_color(&session, background, no_color);
    session.send("\x1b").unwrap();
    expect_input_ready(
        &session,
        common::DEFAULT_TIMEOUT,
        "empty-output details closed",
    );
    session.send("后台-draft").unwrap();
    common::expect_input_line(
        &session,
        "后台-draft",
        common::DEFAULT_TIMEOUT,
        "idle typing",
    );
    session.resize(12, 32).unwrap();
    common::expect_screen_rows(
        &session,
        |view| {
            view.lines()
                .any(|line| line.trim_end().ends_with(" 1 running"))
        },
        common::DEFAULT_TIMEOUT,
        "compact status preserves the task conclusion",
    );
    session.resize(40, 100).unwrap();
    common::expect_input_line(
        &session,
        "后台-draft",
        common::DEFAULT_TIMEOUT,
        "resize retained draft",
    );
    session.send("\x15").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "clear draft");
    let marker = common::turn_status_marker(&session);
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    common::expect_turn_complete_after(
        &session,
        &marker,
        common::LIVE_TURN_BUDGET,
        "completion notification starts and finishes a new foreground turn",
    );
    common::expect_screen_rows_settled(
        &session,
        |view| {
            let statistics = view.lines().position(|line| line.contains("· turn "));
            let unread = view.lines().position(|line| {
                line.contains("danger-full-access") && line.contains("1 new result")
            });
            matches!((statistics, unread), (Some(a), Some(b)) if a != b)
                && view.contains("ctx ")
                && !common::turn_status_line(view).contains("still running")
        },
        common::LIVE_TURN_BUDGET,
        "statistics and unread result remain on their own surfaces",
    );
    expect_completed_status_detail(&mut session, background, no_color);
    close(session);
}

fn expect_completed_status_detail(session: &mut PtySession, background: &str, no_color: bool) {
    open(session);
    screen(session, "STATUS_RESULT_READY");
    screen(session, "Status:   completed · exit 0");
    screen(session, "Runtime:");
    assert_detail_frame(
        session,
        if no_color {
            "Default"
        } else if background == "0;15" {
            "Rgb(118, 118, 118)"
        } else {
            "Rgb(158, 158, 158)"
        },
    );
    let panel = session.render(common::screen_contents);
    let (_, panel) = task_panel(&panel).unwrap();
    assert!(
        !panel.contains("k stop"),
        "completed tasks have no stop hint: {panel}"
    );
}

#[test]
fn dark_background_status_animates_and_results_preserve_turn_statistics() {
    background_status_theme("15;0", false);
}

#[test]
fn light_background_status_animates_and_results_preserve_turn_statistics() {
    background_status_theme("0;15", false);
}

#[test]
fn no_color_background_status_animates_and_results_preserve_turn_statistics() {
    background_status_theme("15;0", true);
}

#[test]
fn urgent_tip_shares_the_footer_and_survives_task_browsing_and_resize() {
    let (env, _release) = task_env("background-with-tip");
    let calls = [
        shell(
            "with-tip",
            "echo TIP_TASK_OUTPUT; while [ ! -f release ]; do sleep 0.1; done",
            "Tip alongside work",
        ),
        json!({"id":"advice","name":"set_tip","input":{"priority":"urgent","message":"REVIEW_JOB"}}),
    ];
    let mut session = spawn_for_calls(&env, &calls);
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "tip task ready");
    let before = common::turn_status_marker(&session);
    send_calls(&env, &mut session, &calls);
    expect_parent_complete(&session, &before);
    common::expect_screen(
        &session,
        |s| {
            s.rsplit_once('─').is_some_and(|(_, footer)| {
                footer.contains("1 terminal")
                    && footer.contains("REVIEW_JOB")
                    && !footer.contains("↓ to view")
            })
        },
        common::DEFAULT_TIMEOUT,
        "task counts and urgent advice share one footer",
    );
    session.resize(40, 40).unwrap();
    expect_stable_region(
        &session,
        common::DEFAULT_TIMEOUT,
        "urgent advice survives narrow footer",
        |rows| {
            rows.rsplit_once('─').and_then(|(_, footer)| {
                (footer.contains("REVIEW_JOB") && footer.trim().lines().count() == 1)
                    .then(|| footer.to_owned())
            })
        },
    );
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "wide input restored");
    open(&mut session);
    screen(&session, "TIP_TASK_OUTPUT");
    assert!(
        session.render(|s| s
            .contents()
            .rsplit_once('─')
            .is_some_and(|(_, f)| f.contains("REVIEW_JOB"))),
        "urgent interaction feedback remains visible while browsing"
    );
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    close(session);
}

/// A `Monitor` call is carded like a backgrounded shell: the watched command,
/// its label and the task it started. The rest of its result is an instruction
/// to the model and stays off the screen.
#[test]
fn monitor_card_shows_the_watch_not_the_model_instruction() {
    let (env, _release) = task_env("monitor-card");
    if env.is_live() {
        return;
    }
    let session = start(
        &env,
        &[json!({
            "id": "watch",
            "name": "Monitor",
            "input": {"command": "echo MONITOR_FIRED", "description": "Watch for the marker"},
        })],
    );
    let view = screen(&session, "watching (");
    for shown in ["Monitor(echo MONITOR_FIRED)", "Watch for the marker"] {
        assert!(view.contains(shown), "card is missing {shown:?}:\n{view}");
    }
    // The card body is capped, so check the start of the model text: a body
    // that showed it would be cut off before "Keep working".
    for hidden in ["Monitor started", "You will be"] {
        assert!(!view.contains(hidden), "card shows {hidden:?}:\n{view}");
    }
    close_after_unread(session);
}

/// An unread failure is red on the status row at the turn ends around it, not
/// at every later turn end: after that it is one of the footer's new results.
#[test]
fn an_old_unread_failure_leaves_the_status_row_but_stays_a_new_result() {
    let (env, _release) = task_env("background-shell-old-failure");
    if env.is_live() {
        return;
    }
    let mut session = start(&env, &[shell("failed", "exit 7", "Failed background job")]);
    screen(&session, "1 background task failed");
    let failed_row = |view: &str| {
        view.lines()
            .any(|line| line.starts_with("1 background task failed"))
    };
    let mut extra_turns = 0;
    while failed_row(&session.render(common::screen_contents)) {
        assert!(
            extra_turns < 2,
            "an old failure must not repeat at every turn end:\n{}",
            session.render(common::screen_contents)
        );
        let prompt = env.prompt(
            "Calculate 2+2 and reply with 'The answer is N'.",
            "single_turn_text",
        );
        common::run_turn(
            &mut session,
            &prompt,
            common::LIVE_TURN_BUDGET,
            "later turn",
        );
        extra_turns += 1;
    }
    let view = screen(&session, "1 new result");
    assert!(!failed_row(&view), "{view}");
    close_after_unread(session);
}

/// Exit without reading the result, so the test sees it as still unread.
fn close_after_unread(mut session: PtySession) {
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "back at input");
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn failed_background_shell_exposes_unread_result_and_exit_code() {
    let (env, _release) = task_env("background-shell-failure");
    let mut session = start(
        &env,
        &[shell(
            "failed",
            "echo FAILURE_EVIDENCE >&2; exit 7",
            "Failed background job",
        )],
    );
    screen(&session, "1 new result");
    screen(&session, "1 background task failed");
    open(&mut session);
    screen(&session, "  FAILURE_EVIDENCE");
    screen(&session, "exit 7");
    let view = session.render(common::screen_contents);
    assert!(view.contains("failed"), "failure status:\n{view}");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "result read");
    let view = session.render(common::screen_contents);
    assert!(
        !view.contains("new result"),
        "read result must hide footer:\n{view}"
    );
    common::expect_screen_rows_settled(
        &session,
        |view| {
            view.contains("ctx ")
                && !view
                    .lines()
                    .any(|line| line.starts_with("1 background task failed"))
        },
        common::LIVE_TURN_BUDGET,
        "reading the failed result restores turn statistics",
    );
    session.send("/ps\r").unwrap();
    screen(&session, "Enter details");
    session.send("\r").unwrap();
    screen(&session, "  FAILURE_EVIDENCE");
    close(session);
}

#[test]
fn task_command_enter_opens_the_list_without_also_opening_details() {
    let (env, _release) = task_env("background-task-command-key-owner");
    let mut session = start(
        &env,
        &[shell(
            "key-owner",
            "echo TASK_COMMAND_RESULT; exit 7",
            "Task command keyboard ownership",
        )],
    );
    screen(&session, "1 new result");
    // The editor drains its event batch before parent hooks are polled. Ctrl+A/E
    // give the asynchronous /ps command time to reach the UI in that batch.
    // Its submission Enter must never also navigate the newly opened panel.
    for cursor_pairs in [0, 64, 1024, 8192] {
        let input = format!("/ps\r{}", "\x01\x05".repeat(cursor_pairs));
        session.send(&input).unwrap();
        common::expect_screen_settled(
            &session,
            |s| {
                common::input_and_footer_of(s).is_some_and(|area| {
                    area.contains("Enter details") && !area.contains("Esc task list")
                })
            },
            common::DEFAULT_TIMEOUT,
            &format!("/ps Enter opens only the list ({cursor_pairs} cursor pairs)"),
        );
        session.send("\x1b").unwrap();
        expect_input_ready(&session, common::DEFAULT_TIMEOUT, "task list closed");
    }
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn inspecting_running_task_does_not_acknowledge_its_future_result() {
    let (env, _release) = task_env("background-result-after-peek");
    let calls = [shell(
        "background",
        "echo PEEK_RUNNING; while [ ! -f release ]; do sleep 0.1; done; echo PEEK_FINISHED",
        "Inspect before completion",
    )];
    let mut session = spawn_for_calls(&env, &calls);
    expect_input_ready(&session, Duration::from_secs(30), "ready");
    assert!(!session
        .render(common::screen_contents)
        .contains("↓ to view"));
    let before = common::turn_status_marker(&session);
    send_calls(&env, &mut session, &calls);
    // This transition includes a complete model tool call, before any local UI action.
    screen_with_budget(&session, "1 terminal", common::LIVE_TURN_BUDGET);
    expect_parent_complete(&session, &before);
    open(&mut session);
    screen(&session, "  PEEK_RUNNING");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "back at input");
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    screen(&session, "1 new result");
    open(&mut session);
    screen(&session, "  PEEK_FINISHED");
    close(session);
}

fn start_agent(env: &TestEnv, automatic: bool) -> PtySession {
    let mut session = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[
            ("SUDOCODE_AGENT_AUTO_BG_SECS", "1"),
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
        ],
    );
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, Duration::from_secs(30), "ready");
    let before = common::turn_status_marker(&session);
    let prompt = env.prompt(&format!("Use agent_spawn with agent Verification and run_in_background {}. Its task is to run `while [ ! -f ci-ready ]; do sleep 0.2; done; cat ci-result.txt` and return the exact file content. After spawning finish your turn immediately. Do not poll or wait in the parent. Report any completion notification verbatim.", !automatic), "subagent_workflow");
    session.send(&format!("{prompt}\r")).unwrap();
    common::expect_turn_complete_after(
        &session,
        &before,
        common::LIVE_TURN_BUDGET,
        "agent handed off",
    );
    session
}

#[test]
fn explicit_and_automatic_background_agents_share_the_task_browser() {
    for automatic in [false, true] {
        let (env, _release) = task_env("background-agent-browser");
        fs::write(
            env.workspace_root().join("ci-result.txt"),
            "AGENT_BROWSER_EVIDENCE",
        )
        .unwrap();
        let mut session = start_agent(&env, automatic);
        screen(&session, "1 agent");
        open(&mut session);
        screen(&session, "ci-ready");
        fs::write(env.workspace_root().join("ci-ready"), "ready").unwrap();
        screen(&session, "AGENT_BROWSER_EVIDENCE");
        screen(&session, "completed");
        close(session);
    }
}

#[test]
fn stopping_one_background_task_keeps_its_sibling_running() {
    let (env, _release) = task_env("background-stop-one");
    for name in ["one", "two"] {
        for (level, next) in [("parent", "child"), ("child", "grandchild")] {
            fs::write(
                env.workspace_root().join(format!("{name}-{level}.sh")),
                format!("echo $$ > {name}-{level}.pid\nsh {name}-{next}.sh &\nwait\n"),
            )
            .unwrap();
        }
        fs::write(
            env.workspace_root().join(format!("{name}-grandchild.sh")),
            format!("echo $$ > {name}-grandchild.pid\nwhile [ ! -f release-{name} ]; do sleep 0.1; done\necho {}_FINISHED > {name}-done\ncat {name}-done\n", name.to_uppercase()),
        ).unwrap();
    }
    let mut session = start(
        &env,
        &[
            shell("one", "sh one-parent.sh", "Stop this task"),
            shell("two", "sh two-parent.sh", "Keep this task"),
        ],
    );
    screen(&session, "2 terminals");
    let deadline = Instant::now() + Duration::from_secs(10);
    for name in ["one", "two"] {
        while fs::read_to_string(env.workspace_root().join(format!("{name}-grandchild.pid")))
            .map_or(true, |pid| pid.trim().is_empty())
        {
            assert!(
                Instant::now() < deadline,
                "{name} process tree did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    open(&mut session);
    let details = screen(&session, "Esc task list");
    let (stopped, survivor) = if details.contains("Stop this task") {
        ("one", "two")
    } else {
        assert!(details.contains("Keep this task"), "{details}");
        ("two", "one")
    };
    session.send("k").unwrap();
    screen(&session, "cancelled");
    screen(&session, "1 terminal");
    #[cfg(unix)]
    for level in ["parent", "child", "grandchild"] {
        let pid = fs::read_to_string(env.workspace_root().join(format!("{stopped}-{level}.pid")))
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
            Err(nix::errno::Errno::ESRCH),
            "cancelled was published while {stopped}'s {level} was still present"
        );
    }
    // Both scripts are released; only the task not stopped may finish normally.
    fs::write(env.workspace_root().join("release-one"), "go").unwrap();
    fs::write(env.workspace_root().join("release-two"), "go").unwrap();
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b[A\r").unwrap();
    let result = common::expect_screen(
        &session,
        |s| s.contains("ONE_FINISHED") || s.contains("TWO_FINISHED"),
        Duration::from_secs(30),
        "surviving sibling output",
    );
    screen(&session, "exit 0");
    assert!(result.contains(&format!("{}_FINISHED", survivor.to_uppercase())));
    assert!(!env
        .workspace_root()
        .join(format!("{stopped}-done"))
        .exists());
    assert!(env
        .workspace_root()
        .join(format!("{survivor}-done"))
        .exists());
    close(session);
}

#[test]
fn task_updates_do_not_take_keyboard_ownership_from_questions() {
    let (env, _release) = task_env("background-and-question");
    let mut session = start_with_env(
        &env,
        &[
            shell(
                "background",
                "echo QUESTION_BACKGROUND_OUTPUT; while [ ! -f release ]; do sleep 0.1; done",
                "Background during question",
            ),
            json!({"id":"question","name":"AskUserQuestion","input":{"questions":[{"id":"choice","prompt":"Select the second answer","options":[{"label":"First","value":"First","description":"First option"},{"label":"Second","value":"Second","description":"Second option"}]}]}}),
        ],
        &[("SUDOCODE_NONBLOCKING_INTERACTIONS", "0")],
    );
    expect_stable_region(
        &session,
        Duration::from_secs(90),
        "actual question options, rather than the echoed prompt",
        |view| {
            // Physical rows preserve a header after a full-width wrapped rule.
            let (header_row, header) = view.lines().enumerate().find(|(_, line)| {
                line.starts_with("1/1") && line.contains("Select the second answer")
            })?;
            let (option_row, option) = view
                .lines()
                .enumerate()
                .find(|(_, line)| line.contains("[2] Second"))?;
            Some(format!("{header_row}:{header}\n{option_row}:{option}"))
        },
    );
    screen(&session, "1 terminal");
    let before = common::turn_status_marker(&session);
    session.send("\x1b[B").unwrap();
    expect_stable_region(
        &session,
        Duration::from_secs(90),
        "second answer selected before confirming",
        |view| {
            view.lines()
                .enumerate()
                .find(|(_, line)| line.trim_start().starts_with("> [2] Second"))
                .map(|(row, line)| format!("{row}:{line}"))
        },
    );
    session.send("\r").unwrap();
    expect_parent_complete(&session, &before);
    if env.is_mock() {
        let results: Vec<Value> = env
            .captured_message_bodies()
            .iter()
            .flat_map(|body| {
                wire_requests::request_tool_blocks(&serde_json::from_str(body).unwrap())
            })
            .filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == "question")
            .map(|block| {
                assert_ne!(block["is_error"], true, "question failed: {block}");
                let content = &block["content"];
                let text = content.as_str().map_or_else(
                    || {
                        content
                            .as_array()
                            .expect("question text blocks")
                            .iter()
                            .map(|part| part["text"].as_str().expect("question text"))
                            .collect::<Vec<_>>()
                            .join("")
                    },
                    str::to_owned,
                );
                serde_json::from_str(&text).expect("question result JSON")
            })
            .collect();
        assert!(
            !results.is_empty()
                && results.iter().all(|result| {
                    result["answers"][0]["value"] == "Second"
                        && result["answers"][0]["label"] == "Second"
                }),
            "actual selected answer must reach provider: question_results={results:?}; screen={}",
            common::screen_tail(&session, 5000)
        );
    }
    open(&mut session);
    screen(&session, "  QUESTION_BACKGROUND_OUTPUT");
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    close(session);
}

#[test]
fn task_details_use_the_live_panel_when_history_contains_an_output_frame() {
    let env = TestEnv::new_mock("background-details-retained-history");
    let _release = ReleaseOnDrop(env.workspace_root().to_path_buf());
    let mut call = shell(
        "background",
        "echo CURRENT_TASK_OUTPUT; while [ ! -f release ]; do sleep 0.1; done # CURRENT_COMMAND_MARKER",
        "Task details with literal history",
    );
    // Literal transcript content may resemble a retained partial UI after
    // resize. It must remain visible without becoming the current task frame.
    call["stream_prelude"] = json!(
        "```text\nCommand: RETAINED_COMMAND\n╭─ Output tail · retained history\nHISTORY_FRAME_SENTINEL\n```\n"
    );
    let mut session = start_with_env(
        &env,
        &[call],
        &[
            ("COLORFGBG", "15;0"),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    open(&mut session);
    let view = screen(&session, "  CURRENT_TASK_OUTPUT");
    let (history, _) = view.rsplit_once("Background tasks").unwrap();
    assert!(history.contains("HISTORY_FRAME_SENTINEL"), "{view}");
    assert!(history.contains("╭─ Output tail"), "{view}");
    expect_stable_region(
        &session,
        common::DEFAULT_TIMEOUT,
        "current command remains separate from literal history",
        |view| detail_command_region(view, "CURRENT_COMMAND_MARKER"),
    );
    assert_detail_frame(&session, "Rgb(158, 158, 158)");
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    close(session);
}

#[test]
fn task_browser_resizes_and_returns_to_fast_prompt_input() {
    let (env, _release) = task_env("background-resize-input");
    let mut session = start_with_env(
        &env,
        &[shell(
            "background",
            "echo 'RESIZE_OUTPUT 中文 🚀'; echo; echo AFTER_EMPTY_LINE; while [ ! -f release ]; do sleep 0.1; done # wrapped-command-中文-🚀-with-a-long-tail-for-resizing",
            "A long background terminal title with 中文 and a wide emoji 🚀",
        )],
        &[
            ("COLORFGBG", "15;0"),
            ("NO_COLOR", ""),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ],
    );
    screen(&session, "1 terminal");
    open(&mut session);
    screen(&session, "Command:");
    expect_stable_region(
        &session,
        common::DEFAULT_TIMEOUT,
        "output preserves its internal empty row and wide characters",
        |view| {
            detail_frame_region(view).filter(|frame| {
                frame.lines().collect::<Vec<_>>().windows(3).any(|rows| {
                    rows[0].contains("RESIZE_OUTPUT 中文 🚀")
                        && rows[1].trim().trim_matches('│').trim().is_empty()
                        && rows[2].contains("AFTER_EMPTY_LINE")
                })
            })
        },
    );
    assert_detail_frame(&session, "Rgb(158, 158, 158)");
    session.resize(30, 45).unwrap();
    screen(&session, "  RESIZE_OUTPUT");
    screen(&session, "Command:");
    assert_detail_frame(&session, "Rgb(158, 158, 158)");
    session.resize(12, 45).unwrap();
    expect_stable_region(
        &session,
        common::DEFAULT_TIMEOUT,
        "small detail viewport yields its decoration before controls",
        |view| {
            let (top, panel) = task_panel(view)?;
            (panel.contains("AFTER_EMPTY_LINE")
                && panel.contains("k stop")
                && !panel.contains("Runtime:")
                && !panel.contains("Output tail · rows")
                && !panel.contains("Enlarge terminal"))
            .then(|| format!("{top}:{panel}"))
        },
    );
    session.resize(40, 120).unwrap();
    screen(&session, "Full output:");
    expect_stable_region(
        &session,
        common::DEFAULT_TIMEOUT,
        "resizing preserves the command across its hanging continuation rows",
        |view| detail_command_region(view, "wrapped-command-中文-🚀"),
    );
    assert_detail_frame(&session, "Rgb(158, 158, 158)");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "browser closed");
    let prompt = session.render(common::screen_contents);
    let separator = "─".repeat(120);
    let input = prompt
        .rsplit(&separator)
        .nth(1)
        .expect("current input slot");
    assert!(
        input.contains('❯') && !input.contains("Shell details") && !input.contains("Esc task list"),
        "closing the resized browser restores the current input slot: {prompt}"
    );
    session.send("FAST_INPUT_AFTER_TASK_VIEW").unwrap();
    common::expect_input_line(
        &session,
        "FAST_INPUT_AFTER_TASK_VIEW",
        common::DEFAULT_TIMEOUT,
        "prompt remains responsive",
    );
    session.send("\x15").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "draft cleared");
    session.send("\x1b[BFAST_INPUT_FROM_FOOTER").unwrap();
    common::expect_input_line(
        &session,
        "FAST_INPUT_FROM_FOOTER",
        common::DEFAULT_TIMEOUT,
        "typing returns footer focus to input without dropping batched keys",
    );
    session.send("\x15").unwrap();
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn leaving_the_session_reaps_background_processes() {
    let (env, _release) = task_env("background-session-close");
    let mut session = start(&env, &[shell("background", "echo READY_FOR_CLOSE; while [ ! -f release ]; do sleep 0.1; done; echo leaked > leaked.txt", "Session-owned job")]);
    screen(&session, "1 terminal");
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        assert!(
            !env.workspace_root().join("leaked.txt").exists(),
            "background process survived session close"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn exiting_during_a_foreground_tool_reaps_both_process_groups() {
    let (env, _release) = task_env("background-close-during-turn");
    let mut session = start(
        &env,
        &[shell(
            "background",
            "while [ ! -f release ]; do sleep 0.1; done; echo leaked > background-leaked.txt",
            "Background cleanup fixture",
        )],
    );
    screen(&session, "1 terminal");
    send_calls(
        &env,
        &mut session,
        &[
            json!({"id":"foreground","name":"Bash","input":{"command":"touch foreground-ready; while [ ! -f foreground-release ]; do sleep 0.1; done; echo leaked > foreground-leaked.txt","description":"Foreground cleanup fixture"}}),
        ],
    );
    let deadline = Instant::now() + common::LIVE_TURN_BUDGET;
    while !env.workspace_root().join("foreground-ready").exists() {
        assert!(
            Instant::now() < deadline,
            "foreground fixture never started"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    for file in ["release", "foreground-release"] {
        fs::write(env.workspace_root().join(file), "go").unwrap();
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        for file in ["background-leaked.txt", "foreground-leaked.txt"] {
            assert!(
                !env.workspace_root().join(file).exists(),
                "process survived session close: {file}"
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The tools promise "end your turn — you will be notified". A shell that
/// finishes while the prompt is idle must reach the model by itself: nobody
/// types after the launch turn ends.
#[test]
fn a_background_shell_finishing_at_an_idle_prompt_reports_to_the_model() {
    let (env, _release) = task_env("background-idle-wake");
    let mut session = start(
        &env,
        &[shell(
            "wake",
            "while [ ! -f release ]; do sleep 0.1; done; echo IDLE_WAKE_OUTPUT",
            "Idle wake fixture",
        )],
    );
    let before = common::turn_status_marker(&session);
    let launched = env.is_mock().then(|| env.captured_message_count());
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    common::expect_screen(
        &session,
        |s| s.contains("Background task \"Idle wake fixture\" completed (exit 0)"),
        common::LIVE_TURN_BUDGET,
        "completion shown in scrollback",
    );
    common::expect_turn_complete_after(
        &session,
        &before,
        common::LIVE_TURN_BUDGET,
        "the completion ran a turn with no human input",
    );
    if let Some(launched) = launched {
        let bodies = env.captured_message_bodies();
        let woke = &bodies[launched..];
        assert!(
            woke.iter()
                .any(|body| body.contains("<task-notification>")
                    && body.contains("IDLE_WAKE_OUTPUT")),
            "the model never received the finished shell: {woke:?}"
        );
    }
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "back at input");
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

/// `/exit` while the provider is still answering ends that turn (`Close`
/// aborts in-flight work). A finished task now starts turns at idle, so a
/// turn under a racing `/exit` is ordinary and must not hold shutdown.
#[test]
fn exiting_while_the_provider_is_answering_cancels_the_turn() {
    let (env, _release) = task_env("exit-cancels-streaming-turn");
    if !env.is_mock() {
        // The stall is a mock control; a live provider has no such switch.
        return;
    }
    // Never released: the mock holds its stream until its own deadline.
    let stall = env.workspace_root().join("stream-never-released");
    let calls = [
        json!({"id":"stalled","name":"Bash","input":{"command":"echo unreachable","description":"Stalled stream fixture"},"stream_wait_for":stall}),
    ];
    let mut session = spawn_for_calls(&env, &calls);
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, Duration::from_secs(30), "ready");
    send_calls(&env, &mut session, &calls);
    let deadline = Instant::now() + common::DEFAULT_TIMEOUT;
    while env.captured_message_count() == 0 {
        assert!(
            Instant::now() < deadline,
            "the turn never reached the provider"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Let the stream reach its stall point before leaving.
    std::thread::sleep(Duration::from_millis(500));
    let exit_started = Instant::now();
    session.set_default_timeout(Duration::from_secs(45));
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    let took = exit_started.elapsed();
    assert!(
        took < Duration::from_secs(10),
        "exit waited for the stalled turn instead of cancelling it: {took:?}"
    );
}

/// Run the same real-shell workload against baseline and candidate releases.
#[test]
#[ignore = "manual release A/B measurement"]
fn release_background_task_input_measurement() {
    use common::render_measurement::{measure_keys, report_resources};
    let (env, _release) = task_env("background-input-measurement");
    let mut session = start(
        &env,
        &[shell(
            "background",
            &common::render_measurement::background_output_command(None),
            "Background output workload",
        )],
    );
    // start already waits for the parent turn; measure while the producer lives.
    common::expect_screen_rows(
        &session,
        |view| {
            view.lines()
                .any(|line| line.contains("danger-full-access") && line.contains("1 terminal"))
        },
        Duration::from_secs(30),
        "background producer active before measurement",
    );
    report_resources("background_before_wait");
    std::thread::sleep(Duration::from_secs(5));
    report_resources("background_after_wait");
    measure_keys(&mut session, "background_output");
    report_resources("background_after_input");
    if session.render(|screen| screen.contents().contains("1 terminal")) {
        open(&mut session);
        report_resources("background_detail_before_wait");
        std::thread::sleep(Duration::from_secs(5));
        report_resources("background_detail_after_wait");
        session.send("\x1b").unwrap();
        screen(&session, "Enter details");
        session.send("\x1b").unwrap();
        expect_input_ready(&session, common::DEFAULT_TIMEOUT, "detail closed");
    }
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn stopping_a_background_agent_cancels_its_running_child_tool() {
    let (env, _release) = task_env("background-agent-stop");
    fs::write(
        env.workspace_root().join("ci-result.txt"),
        "CANCELLED_AGENT_MUST_NOT_FINISH",
    )
    .unwrap();
    let mut session = start_agent(&env, false);
    screen(&session, "1 agent");
    open(&mut session);
    screen(&session, "ci-ready");
    session.send("k").unwrap();
    screen(&session, "cancelled");
    fs::write(env.workspace_root().join("ci-ready"), "ready").unwrap();
    close(session);
    let manifest_dir = env.workspace_root().join(".sudocode-agents");
    for entry in fs::read_dir(manifest_dir).unwrap().flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "json") {
            let manifest: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            assert_ne!(
                manifest["status"], "completed",
                "stopped child cannot complete normally: {manifest}"
            );
        }
    }
}

#[test]
fn large_background_output_has_a_bounded_preview_and_a_complete_log() {
    let (env, _release) = task_env("background-bounded-output");
    let mut session = start(&env, &[shell("large", "echo LOG_PREAMBLE_STDOUT; echo LOG_PREAMBLE_STDERR >&2; echo FIRST_LOG_EVIDENCE; i=0; while [ $i -lt 2000 ]; do echo OUTPUT_FILLER_01234567890123456789; i=$((i+1)); done; echo LAST_LOG_EVIDENCE", "Large background output")]);
    screen(&session, "1 new result");
    session.resize(45, 240).unwrap();
    open(&mut session);
    let view = screen(&session, "  LAST_LOG_EVIDENCE");
    screen(&session, "exit 0");
    let (_, panel) = task_panel(&view).unwrap();
    assert!(
        !panel
            .lines()
            .any(|line| line.trim() == "FIRST_LOG_EVIDENCE"),
        "preview is a tail, not an unbounded log"
    );
    let path = details_log_path(&session, "  LAST_LOG_EVIDENCE");
    let path = std::path::Path::new(&path);
    assert_eq!(
        path.parent().unwrap().canonicalize().unwrap(),
        std::env::temp_dir()
            .join("sudocode-background-shells")
            .canonicalize()
            .unwrap()
    );
    let full = fs::read_to_string(path).unwrap();
    assert!(full.len() > 24 * 1024);
    // Login profiles may emit startup diagnostics before the fixture (MSYS2
    // does on first use). Keep that external output and verify the fixture's
    // complete ordered payload with either platform's line endings.
    let mut lines = full.lines();
    assert_eq!(
        lines.find(|line| *line == "LOG_PREAMBLE_STDOUT"),
        Some("LOG_PREAMBLE_STDOUT"),
        "full log prefix: {:?}",
        full.chars().take(200).collect::<String>()
    );
    assert_eq!(lines.next(), Some("LOG_PREAMBLE_STDERR"));
    assert_eq!(lines.next(), Some("FIRST_LOG_EVIDENCE"));
    for index in 0..2000 {
        assert_eq!(
            lines.next(),
            Some("OUTPUT_FILLER_01234567890123456789"),
            "full log filler record {index}"
        );
    }
    assert_eq!(lines.next(), Some("LAST_LOG_EVIDENCE"));
    assert!(lines.next().is_none(), "unexpected records after log end");
    let range = panel
        .lines()
        .find(|line| line.contains("Output tail · rows"))
        .unwrap()
        .trim()
        .to_string();
    session.send("\x1b[5~").unwrap();
    common::expect_screen_rows_settled(
        &session,
        |view| {
            let Some((_, panel)) = task_panel(view) else {
                return false;
            };
            panel.contains("Output tail · rows")
                && !panel.contains(&range)
                && !panel
                    .lines()
                    .any(|line| line.contains("  LAST_LOG_EVIDENCE"))
        },
        common::DEFAULT_TIMEOUT,
        "page-up moves the bounded output viewport",
    );
    session.send("\x1b[6~").unwrap();
    screen(&session, "  LAST_LOG_EVIDENCE");
    close(session);
}

#[test]
fn completion_during_a_partial_tool_stream_does_not_relaunch_finished_shells() {
    let env = TestEnv::new_mock("background-partial-stream-no-replay");
    let _release = ReleaseOnDrop(env.workspace_root().to_path_buf());
    let mut calls = (0..3)
        .map(|index| {
            shell(
                &format!("launch-{index}"),
                &format!("echo ONCE_{index} >> launches.txt; echo done > done-{index}"),
                &format!("Launch {index} once"),
            )
        })
        .collect::<Vec<_>>();
    let release = env.workspace_root().join("release");
    calls[0]["stream_wait_for"] = json!(release.to_string_lossy());
    calls[0]["stream_pause_at"] = json!("tool_stop");
    let mut session = spawn_for_calls(&env, &calls);
    session.resize(40, 100).unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "ready");
    let before = common::turn_status_marker(&session);
    send_calls(&env, &mut session, &calls);
    // The first shell finishes while the provider still holds its next tool.
    // Require the completion to reach the model before releasing that stream.
    let deadline = Instant::now() + common::DEFAULT_TIMEOUT;
    while env.captured_message_count() < 2 {
        assert!(
            Instant::now() < deadline,
            "completion did not reach the model during the partial stream"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(release, "go").unwrap();
    expect_parent_complete(&session, &before);
    let deadline = Instant::now() + common::DEFAULT_TIMEOUT;
    while (0..3).any(|index| !env.workspace_root().join(format!("done-{index}")).exists()) {
        assert!(
            Instant::now() < deadline,
            "the remaining shells did not run"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let launches = fs::read_to_string(env.workspace_root().join("launches.txt")).unwrap();
    let mut launches = launches.lines().collect::<Vec<_>>();
    launches.sort_unstable();
    assert_eq!(launches, ["ONCE_0", "ONCE_1", "ONCE_2"]);
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn completed_task_history_prunes_in_the_open_session_without_losing_running_work() {
    let (env, _release) = task_env("background-history-retention");
    let mut session = start(
        &env,
        &[
            shell("retired", "echo OLD_TASK_LOG", "HISTORY_RETIRED"),
            shell(
                "active",
                "echo RUNNING_TASK_KEPT; while [ ! -f release ]; do sleep 0.1; done",
                "HISTORY_ACTIVE",
            ),
        ],
    );
    screen(&session, "1 new result");
    session.resize(45, 240).unwrap();
    session.send("/ps\r").unwrap();
    screen(&session, "2 in this session");
    session.send("\x1b[B\r").unwrap();
    let log = details_log_path(&session, "  OLD_TASK_LOG");
    // Keep the old task selected, but return control to the ordinary prompt.
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    session.send("\x1b").unwrap();
    expect_input_ready(&session, common::DEFAULT_TIMEOUT, "history read");

    let calls = (0..50)
        .map(|index| {
            shell(
                &format!("recent-{index}"),
                &format!("echo HISTORY_RESULT_{index:02}"),
                &format!("HISTORY_KEEP_{index:02}"),
            )
        })
        .collect::<Vec<_>>();
    complete_history_batch(&env, &mut session, &calls);
    expect_stable_region(
        &session,
        common::LIVE_TURN_BUDGET,
        "50 completed results plus the original running task",
        |view| {
            view.lines()
                .enumerate()
                .find(|(_, line)| {
                    line.contains("danger-full-access")
                        && line.contains("1 terminal · 50 new results")
                })
                .map(|(row, line)| format!("{row}:{line}"))
        },
    );
    session.send("/ps\r").unwrap();
    screen(&session, "51 in this session");
    session.send(&"\x1b[A".repeat(51)).unwrap();
    screen(&session, "❯ HISTORY_ACTIVE");
    session.send("\r").unwrap();
    screen(&session, "RUNNING_TASK_KEPT");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    let seen = inspect_history(&mut session, 51);
    assert!(
        seen.iter().all(|title| !title.contains("HISTORY_RETIRED")),
        "pruned history cannot stay in the UI"
    );
    assert_eq!(
        seen.len(),
        51,
        "one active task and all 50 retained results"
    );
    assert!(
        fs::read_to_string(log).unwrap().contains("OLD_TASK_LOG"),
        "pruning memory does not delete the complete shell log"
    );
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    session.send("\x1b").unwrap();
    expect_input_ready(
        &session,
        common::DEFAULT_TIMEOUT,
        "retention browser closed",
    );
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    assert_tools_dispatched_once(&env, calls.len() + 2);
}

/// Visit the retained rows through the actual list/detail controls.
fn inspect_history(session: &mut PtySession, count: usize) -> std::collections::BTreeSet<String> {
    session.send(&"\x1b[A".repeat(count)).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..count {
        session.send("\r").unwrap();
        let view = screen(session, "Esc task list");
        let title = view
            .lines()
            .find(|line| line.contains("Shell details"))
            .unwrap();
        seen.insert(title.trim().to_string());
        session.send("\x1b").unwrap();
        screen(session, "Enter details");
        session.send("\x1b[B").unwrap();
    }
    seen
}

fn complete_history_batch(env: &TestEnv, session: &mut PtySession, calls: &[Value]) {
    // Separate batch generation from completion steering: retain every real
    // worker until the launch turn ends, then test the same history overflow.
    let release = env.workspace_root().join("history-fill-release");
    assert!(!release.exists(), "one fill batch per fixture");
    let calls = calls
        .iter()
        .map(|call| {
            let mut call = call.clone();
            let command = call["input"]["command"].as_str().unwrap();
            call["input"]["command"] = json!(format!(
                "{command}; while [ ! -f history-fill-release ]; do sleep 1; done"
            ));
            call
        })
        .collect::<Vec<_>>();
    let before = common::turn_status_marker(session);
    send_calls(env, session, &calls);
    expect_parent_complete(session, &before);
    fs::write(release, "go").unwrap();
}

#[test]
fn task_history_retains_inspected_results_and_late_completions() {
    let (env, _release) = task_env("background-history-lru");
    let mut session = start(
        &env,
        &[
            shell(
                "late",
                "echo LONG_RUNNING; while [ ! -f release ]; do sleep 0.1; done; echo LATE_RESULT",
                "RETENTION_LATE",
            ),
            shell("hot", "echo INSPECTED_RESULT", "RETENTION_HOT"),
        ],
    );
    session.resize(45, 240).unwrap();
    screen(&session, "1 new result");
    let before = common::turn_status_marker(&session);
    send_calls(
        &env,
        &mut session,
        &[shell("cold", "echo UNINSPECTED_RESULT", "RETENTION_COLD")],
    );
    expect_parent_complete(&session, &before);
    screen(&session, "2 new results");

    let calls = (0..48)
        .map(|index| {
            shell(
                &format!("fill-{index}"),
                &format!("echo FILL_RESULT_{index:02}"),
                &format!("RETENTION_FILL_{index:02}"),
            )
        })
        .collect::<Vec<_>>();
    complete_history_batch(&env, &mut session, &calls);
    screen(&session, "1 terminal · 50 new results");

    session.send("/ps\r").unwrap();
    screen(&session, "51 in this session");
    session.send(&"\x1b[B".repeat(51)).unwrap();
    screen(&session, "❯ RETENTION_HOT");
    session.send("\r").unwrap();
    screen(&session, "  INSPECTED_RESULT");
    session.send("\x1b").unwrap();
    screen(&session, "Enter details");
    // Selecting and repainting the next-oldest result is not an inspection.
    session.send("\x1b[A").unwrap();
    screen(&session, "❯ RETENTION_COLD");
    session.send("\x1b").unwrap();
    expect_input_ready(
        &session,
        common::DEFAULT_TIMEOUT,
        "history inspection finished",
    );

    // The earliest-started task completes last, after the inactive limit is full.
    fs::write(env.workspace_root().join("release"), "go").unwrap();
    common::expect_screen_rows_settled(
        &session,
        |view| {
            view.lines().any(|line| {
                line.contains("danger-full-access")
                    && line.contains("49 new results")
                    && !line.contains("terminal")
            })
        },
        common::LIVE_TURN_BUDGET,
        "late completion evicts the uninspected result",
    );
    session.send("/ps\r").unwrap();
    screen(&session, "50 in this session");
    let seen = inspect_history(&mut session, 50);
    assert_eq!(seen.len(), 50, "all retained results remain accessible");
    assert!(seen.iter().any(|title| title.contains("RETENTION_HOT")));
    assert!(seen.iter().any(|title| title.contains("RETENTION_LATE")));
    assert!(seen.iter().all(|title| !title.contains("RETENTION_COLD")));
    close(session);
    assert_tools_dispatched_once(&env, calls.len() + 3);
}
