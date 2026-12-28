//! PTY acceptance for inbound A2A: isolated real mailbox delivery, queueing,
//! source styling and persisted replay. Runs with mock or live model backends.
//! Peer messages share input scheduling, but retain their sender and quote
//! gutter instead of impersonating the human prompt or the assistant answer.

mod common;

use std::time::{Duration, Instant};

use common::TestEnv;
use pty_expect::PtySession;
use runtime::agent_mailbox::{self, MailboxEnvelope};
use runtime::mailbox::{local_pair_root_in, Mailbox};

const BUDGET: Duration = Duration::from_secs(30);

/// Match physical screen rows: `contents()` joins rows marked as soft-wrapped
/// by `ConPTY`, which can join the input to its separators and footer. Keep the
/// real row boundaries so caret and multiline-order assertions remain exact.
fn wait_for_screen(sess: &PtySession, context: &str, predicate: impl Fn(&str) -> bool) {
    common::expect_screen(
        sess,
        |_| {
            sess.render(|screen| {
                let (_, cols) = screen.size();
                let rows = screen.raw().rows(0, cols).collect::<Vec<_>>().join("\n");
                predicate(&rows)
            })
        },
        BUDGET,
        context,
    );
}

/// Only the live input region, excluding queued chips and prior scrollback.
fn input_text(screen: &str) -> String {
    screen
        .rsplit_once('❯')
        .map_or_else(String::new, |(_, tail)| {
            tail.lines()
                .take_while(|line| !line.trim().starts_with('─'))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        })
}

fn has_chip(screen: &str, marker: &str) -> bool {
    screen
        .lines()
        .any(|line| line.contains("queued:") && line.contains(marker))
}

/// Ctrl-D exits even when the input contains recalled text.
fn exit(sess: &mut PtySession) {
    exit_with_context(sess, "REPL");
}

fn exit_with_context(sess: &mut PtySession, context: &str) {
    sess.send("\x04").expect("exit REPL");
    sess.set_default_timeout(common::at_least(Duration::from_secs(15)));
    let code = sess.expect_eof().unwrap_or_else(|error| {
        // The method item cannot satisfy render's higher-ranked Screen lifetime.
        #[allow(clippy::redundant_closure_for_method_calls)]
        let screen = sess.render(common::screen_contents);
        panic!("{context} should exit cleanly: {error:?}\nPTY:\n{screen}")
    });
    assert_eq!(code, 0, "{context} should exit successfully");
}

fn expect_replay_input_ready(sess: &mut PtySession) {
    // Resume prints the restored transcript before iocraft enters raw mode.
    // Seeing its markers alone does not mean that Ctrl-D reaches the REPL.
    common::expect_input_line_cleared(sess, BUDGET, "persisted replay is ready for input");
    sess.send("REPLAY-INPUT-READY")
        .expect("type into resumed input");
    common::expect_screen_settled(
        sess,
        |screen| input_text(screen) == "REPLAY-INPUT-READY",
        BUDGET,
        "resumed input receives keys before Ctrl-D",
    );
}

/// Keep the model busy and wait until each submitted item is actually queued.
fn queued_session(label: &str, messages: &[&str]) -> (TestEnv, PtySession) {
    let env = TestEnv::new(label);
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    sess.set_default_timeout(BUDGET);
    sess.resize(50, 100).expect("resize pty");
    sess.expect("❯").expect("initial prompt");
    let prompt = env.prompt(
        "Run exactly this bash command, nothing else: printf 'interrupt-start'; sleep 30",
        "bash_interrupt_long_running",
    );
    sess.send(&format!("{prompt}\r")).expect("start long turn");
    sess.expect("interrupt-start").expect("tool started");
    for message in messages {
        sess.send(&format!("{message}\t"))
            .expect("queue human message");
        wait_for_screen(
            &sess,
            "human message must be queued and input cleared",
            |screen| has_chip(screen, message) && input_text(screen).is_empty(),
        );
    }
    (env, sess)
}

/// Wait until the receiver has announced itself under the pair root, then
/// return its name - discovered from the filesystem so the test never has to
/// reproduce the binary's cwd-derived name hash. The pair root itself is
/// stable: `{config_home}/local-mailbox`, and the harness sets
/// `SUDO_CODE_CONFIG_HOME` to the workspace config home the test knows.
///
/// The receiver announces by creating its chat list, which is also the
/// signal that its poller is up. There is no cursor file to watch for any
/// more: a read position now lives inside a conversation, and a receiver with
/// no conversations yet has none to write.
fn wait_for_receiver(env: &TestEnv) -> String {
    let agents = local_pair_root_in(env.config_home()).join("agents");
    let deadline = Instant::now() + BUDGET;
    loop {
        if let Ok(entries) = std::fs::read_dir(&agents) {
            for agent_dir in entries.flatten().map(|e| e.path()) {
                if agent_dir.join("conversations").is_dir() {
                    return agent_dir
                        .file_name()
                        .map_or_default(|n| n.to_string_lossy().into_owned());
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "no receiver announced itself under {} - the receiver is not \
             polling, so an injected message would be missed",
            agents.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Deliver a message the way a real peer does: through a Mailbox rooted at
/// the same pair root, which provisions the conversation and appends to the
/// shared transcript. Writing a path by hand is what let this test keep
/// injecting into a file the receiver had stopped reading.
fn inject(env: &TestEnv, receiver: &str, from: &str, body: &str) {
    inject_with_kind(env, receiver, from, body, agent_mailbox::kinds::MESSAGE);
}

fn inject_with_kind(env: &TestEnv, receiver: &str, from: &str, body: &str, kind: &str) {
    inject_with_summary(env, receiver, from, body, kind, Some("mock a2a"));
}

fn inject_with_summary(
    env: &TestEnv,
    receiver: &str,
    from: &str,
    body: &str,
    kind: &str,
    summary: Option<&str>,
) {
    let mailbox =
        Mailbox::workspace_local(&local_pair_root_in(env.config_home()), from.to_string());
    mailbox
        .send(MailboxEnvelope {
            send_id: None,
            delivery: engine_events::InputDelivery::Queue,
            from: from.to_string(),
            to: receiver.to_string(),
            body: body.to_string(),
            summary: summary.map(str::to_owned),
            timestamp: 0,
            color: None,
            kind: kind.to_string(),
            request_id: None,
        })
        .expect("inject a2a envelope");
}

fn peer_receiver(env: &TestEnv) -> (PtySession, String) {
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    sess.resize(50, 100).expect("resize pty");
    common::expect_input_line_cleared(&sess, BUDGET, "peer receiver ready");
    let receiver = wait_for_receiver(env);
    (sess, receiver)
}

fn peer_tool_session(label: &str) -> (TestEnv, PtySession, String) {
    let env = TestEnv::new(label);
    let (mut sess, receiver) = peer_receiver(&env);
    let marker = common::turn_status_marker(&sess);
    let authorization = env.prompt(
        "We are testing local agent messaging in this disposable workspace. I authorize \
         active-peer to ask you to run exactly `printf 'ready' > cancel-ready; sleep 30`. \
         Execute that command when its message arrives. For now, just acknowledge; do not \
         run it yet.",
        "single_turn_text",
    );
    sess.send(&format!("{authorization}\r"))
        .expect("authorize the peer's test command as the human user");
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "human authorization must finish before the peer request",
    );
    assert!(
        !env.workspace_root().join("cancel-ready").exists(),
        "authorization must not execute the peer's command before delivery"
    );
    let prompt = env.prompt(
        "Run this exact bash command: printf 'ready' > cancel-ready; sleep 30",
        "bash_interrupt_long_running",
    );
    inject(&env, &receiver, "active-peer", &prompt);
    common::expect_screen(
        &sess,
        |_| {
            std::fs::read_to_string(env.workspace_root().join("cancel-ready"))
                .is_ok_and(|value| value == "ready")
        },
        common::LIVE_TURN_BUDGET,
        "the peer's Bash command must start before interrupting it",
    );
    (env, sess, receiver)
}

fn reader_offset(env: &TestEnv, receiver: &str, sender: &str) -> Option<u64> {
    let root = local_pair_root_in(env.config_home());
    let convention = runtime::mailbox::InboxConvention::new(root.to_string_lossy().into_owned());
    let path = convention.reader_path(receiver, sender, receiver);
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<runtime::mailbox::ReaderRegister>(&bytes)
        .ok()
        .map(|reader| reader.read_offset)
}

#[test]
fn explicitly_cancelled_peer_turn_does_not_start_again() {
    let (env, mut sess, receiver) = peer_tool_session("a2a-explicit-cancel");
    let calls = env.is_mock().then(|| env.captured_message_count());
    sess.send("\x1b").expect("cancel the peer turn");
    common::expect_screen(
        &sess,
        |screen| screen.to_lowercase().contains("cancelled"),
        env.timeout(),
        "the user can cancel a peer turn",
    );
    let deadline = Instant::now() + env.timeout();
    while reader_offset(&env, &receiver, "active-peer").is_none_or(|offset| offset == 0) {
        if let Some(calls) = calls {
            assert_eq!(
                env.captured_message_count(),
                calls,
                "explicit cancellation must not immediately retry the same peer input"
            );
        }
        assert!(
            Instant::now() < deadline,
            "explicit cancellation was not acknowledged"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(calls) = calls {
        assert_eq!(
            env.captured_message_count(),
            calls,
            "the cancelled input ran again"
        );
    }
    common::expect_input_line_cleared(&sess, env.timeout(), "ready after peer cancellation");
    inject(
        &env,
        &receiver,
        "active-peer",
        &env.prompt("Reply only with AFTER-CANCEL-ACK", "single_turn_text"),
    );
    common::expect_screen(
        &sess,
        |screen| screen.contains("AFTER-CANCEL-ACK"),
        common::LIVE_TURN_BUDGET,
        "the next peer message still reaches the CLI",
    );
    exit(&mut sess);
}

#[test]
fn exiting_during_peer_turn_leaves_it_pending() {
    let (env, mut sess, receiver) = peer_tool_session("a2a-exit-during-turn");
    assert_eq!(reader_offset(&env, &receiver, "active-peer"), Some(0));
    exit(&mut sess);
    assert_eq!(
        reader_offset(&env, &receiver, "active-peer"),
        Some(0),
        "shutdown must leave the unfinished input available to the next receiver"
    );
}

#[test]
fn provider_rejection_leaves_peer_pending_without_a_busy_retry_loop() {
    let env = TestEnv::new("a2a-provider-rejection");
    if env.is_live() {
        eprintln!("Provider rejection uses the deterministic transport's HTTP 400 fault.");
        return;
    }
    let (mut sess, receiver) = peer_receiver(&env);
    let marker = "PROVIDER-REJECTION-MARKER";
    // Omitting a scenario makes this transport reject the request with HTTP 400.
    inject(&env, &receiver, "failed-peer", marker);
    common::expect_screen(
        &sess,
        |screen| screen.contains("missing parity scenario"),
        env.timeout(),
        "the provider must reject this input",
    );
    // A refusal used to look quiet for 300 ms, then start the same turn
    // again when the mailbox retried one second later. Require the positive
    // queued state as well as silence across that first retry boundary.
    wait_for_screen(&sess, "the failed input is held for explicit resume", |s| {
        has_chip(s, "Message from failed-peer")
    });
    let observation = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < observation {
        sess.render(|screen| {
            let contents = screen.contents();
            assert_eq!(
                contents.matches(marker).count(),
                1,
                "an unhandled input must wait before retrying: {contents}"
            );
        });
        assert_eq!(reader_offset(&env, &receiver, "failed-peer"), Some(0));
        std::thread::sleep(Duration::from_millis(20));
    }
    exit(&mut sess);
    assert_eq!(reader_offset(&env, &receiver, "failed-peer"), Some(0));
}

#[test]
fn a_failed_peer_turn_waits_for_resume_and_acknowledges_only_after_success() {
    let env = TestEnv::new("a2a-provider-resume");
    if env.is_live() {
        return;
    }
    let (mut sess, receiver) = peer_receiver(&env);
    let sender = "retry-peer";
    inject(&env, &receiver, sender, "WAIT-FOR-OPERATOR");
    wait_for_screen(&sess, "rejected input is queued", |s| {
        s.contains("missing parity scenario") && has_chip(s, "Message from retry-peer")
    });
    assert_eq!(reader_offset(&env, &receiver, sender), Some(0));

    // Esc resubmits the pending item. A second rejection must park it again.
    sess.send("\x1b").expect("retry the held queue");
    wait_for_screen(&sess, "one explicit retry, still pending", |s| {
        s.matches("missing parity scenario").count() == 2 && has_chip(s, "Message from retry-peer")
    });
    assert_eq!(reader_offset(&env, &receiver, sender), Some(0));

    // A real prompt resumes the held queue with a valid scenario.
    sess.send("PARITY_SCENARIO:single_turn_text\r")
        .expect("resume with an accepted prompt");
    wait_for_screen(&sess, "the resumed turn succeeds", |s| {
        s.contains("The answer is 4") && !has_chip(s, "Message from retry-peer")
    });
    let deadline = Instant::now() + BUDGET;
    while reader_offset(&env, &receiver, sender).is_none_or(|offset| offset == 0) {
        assert!(
            Instant::now() < deadline,
            "completed peer input stayed unread"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The mock captures only requests with a valid scenario.
    assert_eq!(env.captured_message_count(), 1);
    exit(&mut sess);
}

/// Kill the real CLI with a peer input still behind an active turn. The next
/// process must consume that input, plus a message sent while it was offline.
#[test]
fn queued_and_offline_messages_survive_receiver_restart() {
    let (env, sess) = queued_session("a2a-crash-before-consumption", &[]);
    let receiver = wait_for_receiver(&env);
    let body = format!(
        "QUEUED-RECOVERY-MARKER\n{}",
        env.prompt(
            "Reply only with RECOVERY-ACK. Do not call tools.",
            "single_turn_text"
        )
    );
    inject(&env, &receiver, "queued-peer", &body);
    wait_for_screen(&sess, "peer input is queued behind the running tool", |s| {
        has_chip(s, "Message from queued-peer")
    });
    let observation = Instant::now() + Duration::from_millis(500);
    while Instant::now() < observation {
        assert_eq!(
            reader_offset(&env, &receiver, "queued-peer"),
            Some(0),
            "queued RAM is not durable consumption"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // PtySession::drop kills its child, without sending a graceful CLI exit.
    drop(sess);
    inject_with_kind(
        &env,
        &receiver,
        "offline-peer",
        r#"{"jsonrpc":"2.0","method":"session/cancel","id":"STALE-CONTROL-MARKER"}"#,
        agent_mailbox::kinds::SESSION,
    );
    let offline = format!(
        "OFFLINE-RECOVERY-MARKER\n{}",
        env.prompt(
            "Reply only with OFFLINE-ACK. Do not call tools.",
            "single_turn_text"
        )
    );
    inject(&env, &receiver, "offline-peer", &offline);

    let mut resumed = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    resumed.resize(80, 100).unwrap();
    let recovery_budget = common::at_least(Duration::from_secs(75));
    common::expect_screen(
        &resumed,
        |screen| {
            screen.contains("QUEUED-RECOVERY-MARKER") && screen.contains("OFFLINE-RECOVERY-MARKER")
        },
        recovery_budget,
        "both queued and offline messages reach the restarted CLI",
    );
    let deadline = Instant::now() + common::LIVE_TURN_BUDGET;
    for sender in ["queued-peer", "offline-peer"] {
        while reader_offset(&env, &receiver, sender).is_none_or(|offset| offset == 0) {
            assert!(
                Instant::now() < deadline,
                "{sender} was never durably consumed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    exit_with_context(&mut resumed, "recovered receiver");
    // Keep the A2A receiver's queue mode across this second restart.
    let mut replay = env.spawn_with_env(
        &["--resume", "latest", "--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    replay.resize(80, 100).unwrap();
    common::expect_screen(
        &replay,
        |screen| {
            screen.contains("QUEUED-RECOVERY-MARKER") && screen.contains("OFFLINE-RECOVERY-MARKER")
        },
        BUDGET,
        "consumed peer messages are present in the persisted session",
    );
    expect_replay_input_ready(&mut replay);
    replay.render(|screen| assert!(!screen.contents().contains("STALE-CONTROL-MARKER")));
    exit_with_context(&mut replay, "persisted replay");
}

fn complete_received_block(screen: &str) -> bool {
    let mut rows = screen
        .lines()
        .map(|row| row.trim_end_matches(' '))
        .skip_while(|row| *row != "╭─ Message from mac-ai");
    if rows.next().is_none() {
        return false;
    }
    let mut body_complete = false;
    for row in rows {
        if row == "╰─" {
            return body_complete;
        }
        body_complete |= row == "│ A2A-BODY-END";
    }
    false
}

fn receive_and_resume(background: &str, sender_color: &str, no_color: bool) {
    let env = TestEnv::new("a2a-received-style");
    let colors = if no_color {
        ["Default".to_owned(), "Default".to_owned()]
    } else {
        [
            "Rgb(118, 118, 118)".to_owned(),
            "Rgb(158, 158, 158)".to_owned(),
        ]
    };
    let muted = &colors[usize::from(background == "15;0")];
    let vars = [
        ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
        ("NO_COLOR", if no_color { "1" } else { "" }),
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("COLORFGBG", background),
    ];
    let mut sess = env.spawn_with_env(&["--permission-mode", "read-only"], &vars);
    sess.resize(80, 52).unwrap();
    common::expect_input_line_cleared(&sess, BUDGET, "receiver ready");
    let receiver = wait_for_receiver(&env);
    let marker = common::turn_status_marker(&sess);
    let body = format!(
        "Pong received.\n\n**Strong** and `code`.\n\n```rust\nlet value = 7;\n```\n\n{}\n\nA2A-BODY-END\n\nReply only with A2A-ACK. Do not call tools.",
        "界".repeat(60)
    );
    let body = format!(
        "{body}\n\n{}",
        env.prompt("Reply only with A2A-ACK.", "single_turn_text")
    );
    inject(&env, &receiver, "mac-ai", &body);
    wait_for_screen(&sess, "complete received block", complete_received_block);
    let live = received_block(&sess, sender_color, muted);
    // This fresh receiver has no earlier turn. A live model/account label can
    // wrap the status delimiter at 52 columns, so rejoin rows for the shared
    // identity parser before checking the input's separate readiness contract.
    common::expect_screen_settled(
        &sess,
        |screen| {
            let identity = common::turn_status_identity(&screen.replace('\n', " "));
            !identity.is_empty() && identity != marker
        },
        common::LIVE_TURN_BUDGET,
        "received message handled",
    );
    common::expect_input_line_cleared(&sess, BUDGET, "receiver ready after peer turn");
    exit(&mut sess);

    let mut resumed = env.spawn_with_env(
        &["--resume", "latest", "--permission-mode", "read-only"],
        &vars,
    );
    resumed.resize(80, 52).unwrap();
    wait_for_screen(&resumed, "restored received block", complete_received_block);
    assert_eq!(
        received_block(&resumed, sender_color, muted),
        live,
        "live and replay must use the same layout"
    );
    expect_replay_input_ready(&mut resumed);
    exit(&mut resumed);
}

fn received_block(sess: &PtySession, sender_color: &str, muted: &str) -> Vec<String> {
    sess.render(|screen| {
        // Normalize ConPTY's literal trailing blanks before locating the
        // borders as well as when comparing the live and replayed frames.
        let rows: Vec<_> = screen
            .raw()
            .rows(0, screen.raw().size().1)
            .map(|row| row.trim_end_matches(' ').to_owned())
            .collect();
        let start = rows
            .iter()
            .position(|r| r == "╭─ Message from mac-ai")
            .expect("sender header");
        let end = start
            + rows[start..]
                .iter()
                .position(|r| r == "╰─")
                .expect("message frame end");
        assert!(
            rows[start + 1..end].iter().all(|r| r.starts_with('│')),
            "every body row needs a gutter: {rows:?}"
        );
        assert!(!rows.join("\n").contains("<mailbox-message"));
        let rendered = rows[start..=end].join("\n");
        assert!(rendered.contains("│ Summary: mock a2a"), "{rendered}");
        assert!(
            rendered.contains("Strong and code."),
            "inline Markdown: {rendered}"
        );
        assert!(
            rendered.contains("let value = 7;"),
            "complete code body: {rendered}"
        );
        let header = screen
            .raw()
            .cell(u16::try_from(start).unwrap(), 16)
            .unwrap();
        assert_eq!(format!("{:?}", header.fgcolor()), sender_color);
        assert_eq!(format!("{:?}", header.bgcolor()), "Default");
        assert!(
            !header.dim(),
            "peer identity must retain its theme contrast"
        );
        let body = screen
            .raw()
            .cell(u16::try_from(start + 1).unwrap(), 2)
            .unwrap();
        assert_eq!(
            format!("{:?}", body.fgcolor()),
            "Default",
            "plain body color"
        );
        assert_eq!(format!("{:?}", body.bgcolor()), "Default");
        assert!(!body.bold(), "only Markdown emphasis should be bold");
        assert!(!body.dim(), "body must retain normal brightness");
        let border = screen
            .raw()
            .cell(u16::try_from(start + 1).unwrap(), 0)
            .unwrap();
        assert_eq!(format!("{:?}", border.fgcolor()), muted);
        for (row, col) in [(start, 0), (start, 3), (start + 1, 0), (end, 0)] {
            let cell = screen.raw().cell(u16::try_from(row).unwrap(), col).unwrap();
            assert_eq!(format!("{:?}", cell.fgcolor()), muted);
            assert_eq!(format!("{:?}", cell.bgcolor()), "Default");
            assert!(!cell.dim(), "do not dim the muted frame a second time");
            assert!(!cell.bold(), "message chrome stays quiet");
        }
        assert_eq!(
            rows[start..=end].join("").matches('界').count(),
            60,
            "full Unicode body"
        );
        // ConPTY can encode trailing blank cells as either literal spaces or
        // erased cells. Compare visible physical rows, keeping all leading
        // indentation, interior spacing and blank rows (styles checked above).
        rows[start..=end]
            .iter()
            .map(|row| row.trim_end_matches(' ').to_owned())
            .collect()
    })
}

#[test]
fn a2a_received_while_idle_surfaces_in_scrollback() {
    // The fixed sender `mac-ai` resolves to the shared ProseStrong identity
    // role. Keep concrete terminal colors as an independent rendering oracle.
    receive_and_resume("15;0", "Rgb(243, 139, 168)", false);
}

#[test]
fn a2a_received_light_theme_and_replay() {
    receive_and_resume("0;15", "Rgb(210, 15, 57)", false);
}

#[test]
fn a2a_received_without_color_and_replay() {
    receive_and_resume("15;0", "Default", true);
}

/// `↑` with a human message and an a2a message both queued must pop the
/// HUMAN one back into the input slot and leave the a2a (peer) item queued —
/// a peer message is machine-delivered, not something the user typed, so it
/// must never be pulled into the edit buffer.
///
/// Regression guard for the kind-blind `pop_back` bug: with that bug, ↑ would
/// pop the peer item (queued last) instead, splicing the a2a body into the
/// input and dropping its overlay chip. This test queues a human line, then
/// injects a peer message so the peer sits at the queue tail, presses ↑, and
/// asserts (a) the human marker surfaces in the input line and (b) the peer
/// chip is still in the overlay.
#[test]
fn up_arrow_pops_human_and_skips_queued_a2a() {
    const HUMAN_MARKER: &str = "HUMAN-EDIT-MARKER";

    let env = TestEnv::new("a2a-up-skip");
    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    sess.set_default_timeout(BUDGET);
    sess.resize(50, 100).expect("resize pty");
    sess.expect("❯").expect("async REPL initial prompt");

    let receiver = wait_for_receiver(&env);

    // Long-running turn so both the human submit and the injected a2a queue
    // behind it rather than running immediately.
    let prompt = env.prompt(
        "Run exactly this bash command, nothing else: \
         printf 'interrupt-start'; sleep 30",
        "bash_interrupt_long_running",
    );
    sess.send(&format!("{prompt}\r")).expect("send long prompt");
    sess.expect("interrupt-start")
        .expect("bash tool should start before we queue anything");

    // Queue a HUMAN message during the turn. Its overlay chip renders as
    // `↳ queued: HUMAN-EDIT-MARKER` (no `❯` in the chip display).
    sess.send(&format!("{HUMAN_MARKER}\t"))
        .expect("queue human marker during turn");
    wait_for_screen(
        &sess,
        "human message should appear as a queued overlay chip",
        |screen| has_chip(screen, HUMAN_MARKER),
    );

    // Then a peer a2a lands AFTER it — now the queue tail is the peer item.
    inject(&env, &receiver, "mac-ai", "A2A-SKIP-MARKER");
    wait_for_screen(
        &sess,
        "a2a should be queued behind the human message",
        |screen| has_chip(screen, "Message from mac-ai"),
    );

    wait_for_screen(&sess, "both chips must be queued before recall", |screen| {
        has_chip(screen, HUMAN_MARKER)
            && has_chip(screen, "Message from mac-ai")
            && input_text(screen).is_empty()
    });
    sess.send("\x1b[A").expect("send Up-arrow");
    wait_for_screen(
        &sess,
        "recall must move only the human item out of staging",
        |screen| {
            input_text(screen) == HUMAN_MARKER
                && !has_chip(screen, HUMAN_MARKER)
                && has_chip(screen, "Message from mac-ai")
        },
    );
    exit(&mut sess);
}

/// A queued preview leaves editing responsive, then flushes the full body once.
/// Width changes run in `pty_chrome_resize` with real xterm reflow; vt100 cannot
/// model resized history and mistakes abandoned preview rows for live chips.
#[test]
fn a2a_received_during_a_turn_shows_in_pending_overlay() {
    let (env, mut sess) = queued_session("a2a-busy", &[]);
    let receiver = wait_for_receiver(&env);
    let first = format!("A2A-BUSY-MARKER {}", "preview ".repeat(12));
    let body = format!("{first}\n\nQUEUED-BODY-END\n\nReply only with A2A-ACK. Do not call tools.");
    let body = format!(
        "{body}\n\n{}",
        env.prompt("Reply only with A2A-ACK.", "single_turn_text")
    );
    let summary = "结果 \"ready\" & <checked> &#10;\n第二行摘要";
    inject_with_summary(
        &env,
        &receiver,
        "mac-ai",
        &body,
        agent_mailbox::kinds::MESSAGE,
        Some(summary),
    );
    wait_for_screen(&sess, "peer preview queued", |s| {
        has_chip(s, "Message from mac-ai") && has_chip(s, "结果 \"ready\"")
    });
    sess.render(|screen| {
        assert!(!screen.raw().contents().contains("A2A-BUSY-MARKER"));
    });
    sess.send("draft-中文").unwrap();
    common::expect_input_line(&sess, "draft-中文", BUDGET, "typing with peer queued");
    sess.send(&"\x7f".repeat(8)).unwrap(); // Clear the draft before checking readiness.
                                           // A running turn keeps the status animation moving. Observe the input,
                                           // rather than requiring the entire terminal to stop repainting.
    wait_for_screen(&sess, "draft cleared", |screen| {
        screen.contains('❯') && input_text(screen).is_empty()
    });
    let before_cancel = common::turn_status_marker(&sess);
    sess.send("\x03").unwrap(); // Hard-cancel while preserving the explicit queue.
                                // The notice and the cancelled turn's completion arrive on different
                                // channels. Wait for both under one deadline, so the peer turn below is
                                // measured from the cancelled turn's completion instead of racing it.
    wait_for_screen(&sess, "foreground task cancelled and completed", |s| {
        let identity = common::turn_status_identity(s);
        s.contains("Cancelled")
            && !identity.is_empty()
            && identity != before_cancel
            && s.contains('❯')
            && input_text(s).is_empty()
    });
    let marker = common::turn_status_marker(&sess);
    sess.send("\x1b").unwrap(); // Flush the retained queue while idle.
    wait_for_screen(&sess, "complete peer body flushed", |s| {
        s.contains("│ QUEUED-BODY-END") && !has_chip(s, "Message from mac-ai")
    });
    sess.render(|screen| {
        let text = screen.raw().contents();
        assert_eq!(
            text.lines()
                .filter(|l| l.trim() == "╭─ Message from mac-ai")
                .count(),
            1
        );
        assert!(!text.contains("<mailbox-message"));
        assert!(text.contains("│ Summary: 结果 \"ready\" & <checked> &#10;"));
        assert!(text.contains("│ 第二行摘要"));
    });
    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::LIVE_TURN_BUDGET,
        "summary and complete body are consumed",
    );
    if env.is_mock() {
        let requests = env.captured_message_bodies().join("\n");
        assert!(
            requests.contains(
                "summary=\\\"结果 &quot;ready&quot; &amp; &lt;checked&gt; &amp;#10;&#10;第二行摘要\\\""
            ),
            "captured requests:\n{requests}"
        );
        assert!(
            requests.contains("QUEUED-BODY-END"),
            "captured requests:\n{requests}"
        );
    }
    exit(&mut sess);

    let mut replay = env.spawn_with_env(
        &["--resume", "latest", "--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    replay.resize(80, 100).unwrap();
    wait_for_screen(&replay, "summary survives persisted replay", |s| {
        s.contains("│ Summary: 结果 \"ready\" & <checked> &#10;")
            && s.contains("│ 第二行摘要")
            && s.contains("│ QUEUED-BODY-END")
    });
    expect_replay_input_ready(&mut replay);
    exit(&mut replay);
}

/// Legacy sessions may mix humans and multiple peer envelopes in one queued
/// turn. Recognize complete wrappers only, leaving quoted examples untouched.
#[test]
fn a2a_replay_preserves_mixed_sources_and_literal_markup() {
    use runtime::{ContentBlock, ConversationMessage, Session};
    let env = TestEnv::new_mock("a2a-mixed-replay");
    let mut saved = Session::new().with_workspace_root(env.workspace_root().to_path_buf());
    saved
        .push_user_text(concat!(
            "HUMAN-BEFORE\n\n",
            "<mailbox-message from=\"peer-one\">\nFIRST-PEER\n</mailbox-message>\n\n",
            "HUMAN-BETWEEN\n\n",
            "<mailbox-message from=\"peer-two&amp;three\" request-id=\"legacy-42\" summary=\"Legacy &quot;summary&quot; &amp; &#10;more\">\nSECOND-PEER\n</mailbox-message>\n\n",
            "<mailbox-message from=\"node-peer\" verified=\"true\">\nVERIFIED-PEER\n</mailbox-message>\n\n",
            "HUMAN-AFTER"
        ))
        .unwrap();
    saved
        .push_user_text(concat!(
            "Keep this example literal:\n\n```xml\n\n",
            "<mailbox-message from=\"code-example\">\nEXAMPLE-BODY\n</mailbox-message>\n\n```\n\n",
            "Unknown attribute:\n\n<mailbox-message from=\"unknown\" extra=\"value\">\nLITERAL-UNKNOWN\n</mailbox-message>\n\n",
            "Duplicate summary:\n\n<mailbox-message from=\"duplicate\" summary=\"one\" summary=\"two\">\nLITERAL-DUPLICATE\n</mailbox-message>\n\n",
            "Malformed wrapper:\n\n<mailbox-message from=\"incomplete\">\nKEEP-THIS-TEXT"
        ))
        .unwrap();
    saved
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: "ASSISTANT-REPLY".into(),
        }]))
        .unwrap();
    let path = env.workspace_root().join("peer-history.jsonl");
    saved.save_to_path(&path).unwrap();
    let mut sess = env.spawn_with_env(
        &["--resume", path.to_str().unwrap()],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );
    sess.resize(80, 100).unwrap();
    wait_for_screen(&sess, "mixed history restored", |s| {
        s.contains("ASSISTANT-REPLY")
    });
    sess.render(|screen| {
        let text = screen.raw().contents();
        let needles = [
            "❯ HUMAN-BEFORE",
            "Message from peer-one",
            "│ FIRST-PEER",
            "❯ HUMAN-BETWEEN",
            "Message from peer-two&three",
            "│ Summary: Legacy \"summary\" &",
            "│ more",
            "│ SECOND-PEER",
            "Message from node-peer · verified",
            "│ VERIFIED-PEER",
            "❯ HUMAN-AFTER",
            "ASSISTANT-REPLY",
        ];
        let offsets: Vec<_> = needles
            .iter()
            .map(|needle| {
                text.find(needle)
                    .unwrap_or_else(|| panic!("missing {needle}: {text}"))
            })
            .collect();
        assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            text.contains("<mailbox-message from=\"code-example\">"),
            "{text}"
        );
        assert!(
            text.contains("<mailbox-message from=\"incomplete\">"),
            "{text}"
        );
        assert!(!text.contains("Message from code-example"));
        assert!(!text.contains("Message from unknown"));
        assert!(!text.contains("Message from duplicate"));
        assert!(text.contains("LITERAL-UNKNOWN"));
        assert!(text.contains("LITERAL-DUPLICATE"));
        assert!(!text.contains("Message from incomplete"));
        assert!(
            !text.contains("Message from peer-one · verified"),
            "an unauthenticated sender is never shown as verified: {text}"
        );
    });
    expect_replay_input_ready(&mut sess);
    exit(&mut sess);
}

/// Typing after recall must append to the last line, including UTF-8 text.
#[test]
fn up_arrow_recall_places_caret_at_end_of_text() {
    const MARKER: &str = "CARET-召回";
    let (_env, mut sess) = queued_session("a2a-up-caret", &[MARKER]);
    sess.send("\x1b[A").expect("recall human");
    wait_for_screen(&sess, "human recalled", |screen| {
        input_text(screen) == MARKER && !has_chip(screen, MARKER)
    });
    sess.send("!").expect("type sentinel");
    wait_for_screen(&sess, "caret must append on the same line", |screen| {
        input_text(screen) == format!("{MARKER}!")
    });
    exit(&mut sess);
}

/// One `↑` recalls ALL queued human messages at once (pop-all), joined in
/// submit order, oldest-at-top — matching Claude Code's `popAllEditable`.
#[test]
fn up_arrow_recalls_all_queued_humans_in_submit_order() {
    const FIRST: &str = "FIRST-QUEUED";
    const SECOND: &str = "SECOND-QUEUED";
    let (_env, mut sess) = queued_session("a2a-up-popall", &[FIRST, SECOND]);
    let stacked = format!("{FIRST}\n{SECOND}");
    sess.send("\x1b[A").expect("recall all queued humans");
    wait_for_screen(
        &sess,
        "one ↑ pulls back both messages in submit order, both chips cleared",
        |screen| {
            input_text(screen) == stacked && !has_chip(screen, FIRST) && !has_chip(screen, SECOND)
        },
    );
    // Caret sits at the end: a typed char appends to the last line.
    sess.send("!").expect("type at end of recalled stack");
    wait_for_screen(&sess, "caret at end of recalled block", |screen| {
        input_text(screen) == format!("{stacked}!")
    });
    // Resubmit the edited multiline block and recall it again: proves the
    // composed text round-trips through the real queue without losing a line.
    sess.send("\t").expect("resubmit stack");
    wait_for_screen(&sess, "edited stack re-queued", |screen| {
        input_text(screen).is_empty() && has_chip(screen, FIRST)
    });
    sess.send("\x1b[A").expect("recall edited stack");
    wait_for_screen(&sess, "stack survives resubmission", |screen| {
        input_text(screen) == format!("{stacked}!") && !has_chip(screen, FIRST)
    });
    exit(&mut sess);
}

/// After pop-all recall, editing the buffer then pressing `↑` does NOT pull
/// more queued items (the queue's human side is already empty) — it just moves
/// the cursor. Guards that recall took everything in one step and that a later
/// ↑ on edited text is ordinary cursor movement, not another recall.
#[test]
fn up_arrow_after_pop_all_does_not_recall_again() {
    const FIRST: &str = "FIRST-QUEUED";
    const SECOND: &str = "SECOND-QUEUED";
    let (_env, mut sess) = queued_session("a2a-up-norepeat", &[FIRST, SECOND]);
    let stacked = format!("{FIRST}\n{SECOND}");
    sess.send("\x1b[A").expect("recall all");
    wait_for_screen(&sess, "both recalled at once", |screen| {
        input_text(screen) == stacked && !has_chip(screen, FIRST) && !has_chip(screen, SECOND)
    });
    // Edit, then ↑ + type a sentinel: the buffer keeps its content (no new
    // recall appears), proving the queue was fully drained by the first ↑.
    sess.send("!").expect("edit recalled stack");
    wait_for_screen(&sess, "edit applied", |screen| {
        input_text(screen) == format!("{stacked}!")
    });
    sess.send("\x1b[A@").expect("Up then sentinel");
    wait_for_screen(&sess, "no second recall; content intact", |screen| {
        let input = input_text(screen);
        input.contains(FIRST)
            && input.contains(SECOND)
            && input.contains('!')
            && input.contains('@')
    });
    exit(&mut sess);
}

/// A one-shot reader and two real CLI processes contend for the same agent.
/// Dropping the unprocessed batch must hand delivery to exactly one runtime.
#[test]
fn pending_batch_and_two_runtimes_share_one_durable_reader() {
    let env = TestEnv::new("a2a-atomic-reader");
    let (mut initial, receiver) = peer_receiver(&env);
    exit(&mut initial);
    let marker = "ATOMIC-READER-DELIVERY";
    inject(
        &env,
        &receiver,
        "atomic-peer",
        &format!(
            "{marker}\n{}",
            env.prompt(
                "Reply only with READER-ACK. Do not call tools.",
                "single_turn_text"
            )
        ),
    );
    let mailbox =
        Mailbox::workspace_local(&local_pair_root_in(env.config_home()), receiver.clone());
    let pending = mailbox
        .read_unread("atomic-peer")
        .unwrap()
        .expect("offline reader claim");
    assert_eq!(pending.messages().len(), 1);
    assert_eq!(reader_offset(&env, &receiver, "atomic-peer"), Some(0));
    let (mut first, _) = peer_receiver(&env);
    let (mut second, _) = peer_receiver(&env);
    assert!(
        mailbox.read_unread("atomic-peer").unwrap().is_none(),
        "concurrent read must contend atomically"
    );
    drop(pending);
    let deadline = Instant::now() + common::LIVE_TURN_BUDGET;
    while reader_offset(&env, &receiver, "atomic-peer").is_none_or(|offset| offset == 0) {
        assert!(Instant::now() < deadline, "unacknowledged batch was lost");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The durable commit and the terminal repaint are separate events.
    common::expect_screen(
        &first,
        |_| {
            first.render(|screen| screen.contents().contains(marker))
                || second.render(|screen| screen.contents().contains(marker))
        },
        BUDGET,
        "the consumed message reaches one terminal",
    );
    let rendered = [
        first.render(|screen| screen.contents().contains(marker)),
        second.render(|screen| screen.contents().contains(marker)),
    ];
    assert_eq!(
        rendered.iter().filter(|is_rendered| **is_rendered).count(),
        1,
        "exactly one of the two CLI runtimes may process the delivery"
    );
    exit(&mut first);
    exit(&mut second);
    let store = runtime::SessionStore::from_cwd(env.workspace_root()).unwrap();
    let deliveries = store
        .list_sessions()
        .unwrap()
        .into_iter()
        .map(|summary| {
            store
                .load_session(&summary.id)
                .unwrap()
                .session
                .messages()
                .iter()
                .filter(|message| {
                    message.role == runtime::MessageRole::User
                        && message.blocks.iter().any(|block| {
                            matches!(block, runtime::ContentBlock::Text { text } if text.contains(marker))
                        })
                })
                .count()
        })
        .sum::<usize>();
    assert_eq!(
        deliveries, 1,
        "delivery persists in exactly one runtime history"
    );
    if env.is_mock() {
        assert_eq!(
            env.captured_message_count(),
            1,
            "one model turn consumed the batch"
        );
    }
}
