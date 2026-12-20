//! PTY smoke test: async REPL is reachable and processes a single turn
//! end-to-end when `SUDOCODE_INTERRUPT_QUEUE_MODE=queue` is set.
//!
//! Guards the wiring landed in PR #297 against a
//! regression that would make the async dispatch panic on startup, deadlock
//! between the input-thread and runner thread, or fail to route a single
//! input through the coordinator's `submit_when_idle` path.
//!
//! ## Scope of this test
//!
//! - Env var flip → dispatch reaches `run_repl_iocraft_dispatch` (not the sync
//!   loop). Verified indirectly: the REPL prompt still renders + a single
//!   turn completes, i.e., the async path is at least as functional as sync
//!   for the idle-then-turn baseline.
//! - `/exit` shuts the coordinator loop cleanly (Exit branch joins the
//!   runner thread, drops the `LiveCli` mutex, telemetry emits).
//!
//! ## Explicitly deferred (needs follow-up scoping)
//!
//! The full "queue N inputs during a running turn → exactly one downstream
//! `/v1/messages` for the combined batch" assertion is not here. That test
//! requires either
//!  1. a mock scenario with a controlled per-request delay so the queue is
//!     provably still-open when the follow-ups are sent, or
//!  2. a live-only test that inspects `captured_message_count` after a slow
//!     real turn.
//!
//! Neither exists in `MockAnthropicService` today. Task #37 follow-up.

mod common;

use common::TestEnv;
use std::path::Path;
use std::time::{Duration, Instant};

/// Async REPL processes a single turn under `SUDOCODE_INTERRUPT_QUEUE_MODE=queue`,
/// then exits cleanly on `/exit`. Baseline smoke — proves the async dispatch is
/// reachable + not deadlocked + telemetry-completion runs.
#[test]
fn async_repl_processes_single_turn_and_exits() {
    let env = TestEnv::new("repl-async-queue-smoke");

    let mut sess = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
    );

    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "async input ready");

    let prompt = env.prompt("What is 2+2? Answer briefly.", "single_turn_text");
    let before = common::turn_status_marker(&sess);
    sess.send(&format!("\x1b[200~{prompt}\x1b[201~"))
        .expect("type prompt into async REPL");
    common::expect_input_line(
        &sess,
        &prompt,
        common::DEFAULT_TIMEOUT,
        "complete async prompt rendered before submission",
    );
    sess.send("\r").expect("submit async prompt");
    common::expect_turn_complete_after(
        &sess,
        &before,
        common::DEFAULT_TIMEOUT,
        "async turn completes before exit",
    );
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "async input restored");

    // A bare "4" can match a startup path or session ID before a request has
    // even been submitted. Assert the actual response and captured request.
    if env.is_mock() {
        common::expect_screen(
            &sess,
            |screen| screen.contains("The answer is 4"),
            common::DEFAULT_TIMEOUT,
            "async mock answer is rendered",
        );
        let requests = env.captured_message_bodies();
        assert_eq!(requests.len(), 1, "one async model request");
        assert!(requests[0].contains("PARITY_SCENARIO:single_turn_text"));
        assert!(
            !requests[0].contains("/exit"),
            "exit is not part of the prompt"
        );
    }

    sess.send("/exit").expect("type /exit");
    common::expect_input_line(
        &sess,
        "/exit",
        common::DEFAULT_TIMEOUT,
        "exit command rendered before submission",
    );
    sess.send("\r").expect("submit /exit");

    // Generous timeout: CI runners (esp. macos-latest) are slower to reap
    // child processes than the local dev box. 30 s comfortably covers the
    // runner-thread join + persist_session + telemetry flush + process
    // teardown even on a congested runner.
    sess.set_default_timeout(common::at_least(Duration::from_secs(30)));
    let exit = sess.expect_eof().unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!(
            "async REPL should exit cleanly after /exit; got error: {e:?}\nPTY screen:\n{screen}"
        )
    });
    assert_eq!(exit, 0, "async REPL clean-exit expected 0; got {exit}");
}

/// Ends the held `!` commands when the test is over, also after a failed
/// check, so no shell is left waiting for its release file.
struct HeldCommands<'a>(&'a Path);

impl HeldCommands<'_> {
    fn release(&self, name: &str) {
        let _ = std::fs::write(self.0.join(format!("release-{name}")), b"");
    }
}

impl Drop for HeldCommands<'_> {
    fn drop(&mut self) {
        self.release("first");
        self.release("second");
    }
}

/// `/exit` typed while a command runs takes effect when that command ends.
/// A line submitted before it that had not started is left unstarted, and the
/// exit says so.
#[test]
fn exit_typed_behind_a_running_command_skips_what_was_queued_before_it() {
    let env = TestEnv::new("repl-exit-skips-unstarted-input");
    let root = env.workspace_root();
    // Each command reports that it started and waits to be released. It then
    // runs a moment longer, so the exit request typed before the release has
    // reached the coordinator when the command ends.
    std::fs::write(
        root.join("hold.sh"),
        ": > \"started-$1\"\nwhile [ ! -e \"release-$1\" ]; do sleep 0.05; done\nsleep 0.5\n",
    )
    .unwrap();
    let held = HeldCommands(root);
    let mut sess = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "input ready");

    sess.send("! sh hold.sh first\r").unwrap();
    let deadline = Instant::now() + common::at_least(Duration::from_secs(30));
    while !root.join("started-first").exists() {
        assert!(
            Instant::now() < deadline,
            "the first command never started\nPTY screen:\n{}",
            sess.render(common::screen_contents)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The coordinator is busy with the first command, so both lines wait
    // behind it.
    sess.send("! sh hold.sh second\r").unwrap();
    sess.send("/exit").unwrap();
    common::expect_input_line(&sess, "/exit", common::DEFAULT_TIMEOUT, "exit typed");
    sess.send("\r").unwrap();
    // The interface has sent its exit request once the line is gone.
    common::expect_screen(
        &sess,
        |screen| !common::input_line_of(screen).contains("/exit"),
        common::DEFAULT_TIMEOUT,
        "the exit request leaves the input line",
    );
    held.release("first");

    sess.set_default_timeout(common::at_least(Duration::from_secs(30)));
    let exit = sess.expect_eof();
    let screen = sess.render(common::screen_contents);
    assert!(
        !root.join("started-second").exists(),
        "a command queued before /exit started after exit was requested\nPTY screen:\n{screen}"
    );
    let exit = exit.unwrap_or_else(|error| {
        panic!("the session did not exit: {error:?}\nPTY screen:\n{screen}")
    });
    assert_eq!(exit, 0, "PTY screen:\n{screen}");
    assert!(
        screen.contains("1 input typed before exit did not run."),
        "the exit did not report the skipped line\nPTY screen:\n{screen}"
    );
    if env.is_mock() {
        assert!(
            env.captured_message_bodies().is_empty(),
            "no line of this session is a prompt"
        );
    }
    let transcript = common::find_session_transcript(&root.join(".scode/sessions"))
        .expect("the first command was saved");
    let saved = std::fs::read_to_string(transcript).unwrap();
    assert!(saved.contains("hold.sh first"), "{saved}");
    assert!(
        !saved.contains("hold.sh second"),
        "a command that never ran was saved: {saved}"
    );
}

/// A paste shown as a placeholder is read only when it is submitted. An exit
/// command inside it ends the session like a typed one.
#[test]
fn a_pasted_exit_command_ends_the_session() {
    let env = TestEnv::new("repl-pasted-exit");
    let mut sess = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&sess, common::DEFAULT_TIMEOUT, "input ready");

    // Three line breaks collapse the paste, so the input line never reads
    // `/exit`.
    sess.send("\x1b[200~/exit\n\n\n\x1b[201~").unwrap();
    common::expect_input_line(
        &sess,
        "[Pasted text #1 +3 lines]",
        common::DEFAULT_TIMEOUT,
        "the paste is shown as a placeholder",
    );
    sess.send("\r").unwrap();

    sess.set_default_timeout(common::at_least(Duration::from_secs(30)));
    let exit = sess.expect_eof().unwrap_or_else(|error| {
        panic!(
            "a pasted /exit did not end the session: {error:?}\nPTY screen:\n{}",
            sess.render(common::screen_contents)
        )
    });
    assert_eq!(exit, 0);
    if env.is_mock() {
        assert!(
            env.captured_message_bodies().is_empty(),
            "the pasted exit command was sent to the model"
        );
    }
}
