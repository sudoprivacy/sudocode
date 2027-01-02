//! Extended thinking is shown, not swallowed.
//!
//! The renderer used to drop every `ThinkingDelta` on the floor and raise only
//! the spinner's "Reasoning…" cue, so a session with `thinking` on (the default)
//! paid for reasoning tokens and displayed none of them. These gates cover the
//! shape that regression would take again.
//!
//! Runs under a PTY rather than against `--print` redirected to a file on
//! purpose. The first version of this feature looked correct in a captured file
//! and was broken on a terminal: it paused the spinner once per delta, and the
//! spinner's `\r` + erase-line then landed mid-line and wiped the reasoning
//! already drawn on that row. A redirect records the escape and shows the text
//! anyway; only a terminal emulator applies it.

use std::time::Duration;

mod common;
use common::TestEnv;

const SAMPLE_CONTENT: &str = "fixture-read-after-thinking-succeeded";

fn assert_sample_returned(env: &TestEnv) {
    // A failed Read still ends the mock turn. Require the file's contents
    // in the actual tool result sent back to the provider.
    let mut results = 0;
    for body in env.captured_message_bodies() {
        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
        let messages = request["messages"].as_array().unwrap();
        let Some(parts) = messages.last().unwrap()["content"].as_array() else {
            continue;
        };
        for part in parts {
            if part["type"] == "tool_result" && part["tool_use_id"] == "read" {
                assert_ne!(part["is_error"], true);
                assert!(part["content"].to_string().contains(SAMPLE_CONTENT));
                results += 1;
            }
        }
    }
    assert_eq!(results, 1);
}

/// Reasoning is written to the transcript led by a dim ✻, with no header row
/// (the live spinner already says "Thinking"), and the answer that follows it
/// still gets the response's •.
#[test]
fn thinking_content_is_rendered_before_the_answer() {
    let env = TestEnv::new_mock("thinking-visible");
    let prompt = env.prompt(
        "What is 17 times 23? Work it out step by step, then give the number.",
        "thinking_then_text",
    );

    let mut sess = env.spawn(&["--permission-mode", "read-only"]);
    sess.set_default_timeout(common::at_least(Duration::from_secs(30)));

    sess.expect("❯").unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("prompt: {e}\nPTY:\n{screen}");
    });

    let marker = common::turn_status_marker(&sess);
    sess.send(&format!("{prompt}\r")).expect("send prompt");

    sess.expect("Reasoning step one").unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("first reasoning delta should render: {e}\nPTY:\n{screen}");
    });
    sess.expect("step two continues the same line")
        .unwrap_or_else(|e| {
            let screen = sess.render(common::screen_contents);
            panic!(
                "a reasoning delta that resumes mid-line must not be erased \
                 by the spinner clear: {e}\nPTY:\n{screen}"
            );
        });
    sess.expect("The answer follows the reasoning")
        .unwrap_or_else(|e| {
            let screen = sess.render(common::screen_contents);
            panic!("the answer must still render after thinking: {e}\nPTY:\n{screen}");
        });
    // Leads are styled apart from their text, so they are checked on the
    // rendered screen rather than in the byte stream. The ✻ marks the dim
    // block as reasoning (without it dim text reads as a faded answer), and
    // the answer keeps the turn's •.
    let screen = sess.render(common::screen_contents);
    assert!(
        !screen.contains("Thinking…"),
        "no header row repeats the spinner's label: {screen}"
    );
    let reasoning: Vec<_> = screen
        .lines()
        .filter(|line| line.contains("Reasoning step"))
        .collect();
    assert!(
        reasoning.len() == 2
            && reasoning[0].starts_with("✻ Reasoning step one")
            && reasoning[1].starts_with("  Reasoning step two"),
        "first row led by ✻, the next indented under it: {reasoning:?}"
    );
    assert!(
        screen
            .lines()
            .any(|line| line.starts_with("• The answer follows the reasoning")),
        "the answer keeps the response's •: {screen}"
    );

    common::expect_turn_complete_after(
        &sess,
        &marker,
        common::at_least(Duration::from_secs(30)),
        "should return to prompt",
    );

    sess.send("/exit\r").expect("send /exit");
    let exit = sess.expect_eof().unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("exit: {e}\nPTY:\n{screen}");
    });
    assert_eq!(exit, 0, "clean exit code");
}

#[test]
fn unfinished_thinking_previews_before_the_signature_and_commits_once() {
    for (text, expected) in [
        ("Literal **partial** line", "✻ Literal **partial** line"),
        ("Complete line.\nStill **partial**", "  Still **partial**"),
    ] {
        let env = TestEnv::new_mock("thinking-preview");
        let gate = env.workspace_root().join("release-signature");
        let path = env.workspace_root().join("sample.txt");
        std::fs::write(&path, SAMPLE_CONTENT).unwrap();
        let batch = serde_json::json!([{
            "id": "read", "name": "Read", "input": {"path": "sample.txt"},
            "stream_wait_for": gate, "stream_pause_at": "thinking_delta",
            "stream_thinking": [
                {"thinking": text, "signature": "fixture-signature"},
                {"thinking": "Next separate summary", "signature": "fixture-next"}
            ]
        }]);
        let prompt = env.prompt(
            &format!("Read the sample. TOOL_BATCH:{batch}"),
            "tool_concurrency",
        );
        let mut session = env.spawn_with_env_at_size(
            &["--permission-mode", "read-only"],
            &[("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue")],
            50,
            120,
        );
        common::expect_input_line_cleared(&session, env.timeout(), "initial prompt");
        let marker = common::turn_status_marker(&session);
        session.send(&format!("{prompt}\r")).unwrap();

        // Observe the screen while the fixture cannot send the signature,
        // a block boundary, or any answer text. Ignore the echoed JSON.
        let shown_once = |screen: &str| {
            screen
                .lines()
                .filter(|row| row.trim_end() == expected)
                .count()
                == 1
                && (!text.contains('\n')
                    || screen
                        .lines()
                        .filter(|row| row.trim_end() == "✻ Complete line.")
                        .count()
                        == 1)
        };
        common::expect_screen(
            &session,
            |s| gate.with_extension("ready").exists() && shown_once(s),
            env.timeout(),
            "unfinished reasoning is visible as literal prose before the signature",
        );
        session.send("keep-draft").unwrap();
        common::expect_input_line(&session, "keep-draft", env.timeout(), "draft");
        std::fs::write(&gate, "release").unwrap();
        common::expect_turn_complete_with_input(
            &session,
            &marker,
            "keep-draft",
            env.timeout(),
            "draft after handoff",
        );
        assert_sample_returned(&env);
        // Neither signed block carries a separator. The terminal must keep
        // them distinct without inserting characters into the saved blocks.
        let both_blocks = |screen: &str| {
            shown_once(screen)
                && screen
                    .lines()
                    .filter(|row| row.trim_end() == "✻ Next separate summary")
                    .count()
                    == 1
        };
        common::expect_screen_settled(
            &session,
            both_blocks,
            env.timeout(),
            "history owns each signed reasoning block once",
        );
        session.send("\x15/exit\r").unwrap();
        assert_eq!(session.expect_eof().unwrap(), 0);

        let mut resumed = env.spawn_with_env_at_size(
            &["--permission-mode", "read-only", "--resume"],
            &[],
            50,
            120,
        );
        common::expect_screen_settled(
            &resumed,
            both_blocks,
            env.timeout(),
            "replay preserves the same reasoning boundaries",
        );
        resumed.send("/exit\r").unwrap();
        assert_eq!(resumed.expect_eof().unwrap(), 0);
    }
}

#[test]
fn thinking_status_precedes_summary_and_signature() {
    let env = TestEnv::new_mock("thinking-status-before-summary");
    let gate = env.workspace_root().join("release-summary");
    let path = env.workspace_root().join("sample.txt");
    std::fs::write(&path, SAMPLE_CONTENT).unwrap();
    let batch = serde_json::json!([{
        "id": "read", "name": "Read", "input": {"path": "sample.txt"},
        "stream_wait_for": gate,
        "stream_pause_at": "thinking_start",
        "stream_thinking": [{"thinking": "", "signature": "fixture-signature"}]
    }]);
    let prompt = env.prompt(
        &format!("Read the sample. TOOL_BATCH:{batch}"),
        "tool_concurrency",
    );
    let mut session = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&session, env.timeout(), "initial prompt");
    let marker = common::turn_status_marker(&session);
    session.send(&format!("{prompt}\r")).unwrap();

    common::expect_screen(
        &session,
        |screen| gate.with_extension("ready").exists() && screen.contains("Thinking..."),
        env.timeout(),
        "terminal shows thinking while the provider is holding the empty block open",
    );
    std::fs::write(gate, "release").unwrap();
    common::expect_turn_complete_after(&session, &marker, env.timeout(), "tool turn finished");
    assert_sample_returned(&env);
    assert!(!session
        .render(common::screen_contents)
        .contains("Thinking..."));
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}
