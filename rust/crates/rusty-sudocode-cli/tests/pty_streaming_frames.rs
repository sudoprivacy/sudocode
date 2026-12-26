//! What a streaming reply costs to draw.

mod common;

use std::time::Duration;

/// The terminal sequence that starts each frame.
const FRAME: &str = "\u{1b}[?2026h";
const CHUNKS: usize = 120;
const CHUNK_INTERVAL_MS: u64 = 40;

/// A frame drawn for new text redraws the status row as well, so the 80 ms
/// animation timer adds none while text keeps arriving. With its own frames it
/// would draw about half as many again.
#[test]
fn a_steady_stream_draws_about_one_frame_per_chunk() {
    let env = common::TestEnv::new_mock("streaming-frames");
    let line = |index| format!("row {index:03}\n");
    let document: String = (0..CHUNKS).map(line).collect();
    let prompt = common::terminal_host::prose_prompt(
        &env,
        &document,
        serde_json::json!({
            "chunk_chars": line(0).chars().count(), "delay_ms": CHUNK_INTERVAL_MS,
            "ready": null, "release": null,
        }),
    );
    let budget = env.timeout() + Duration::from_millis(CHUNK_INTERVAL_MS) * 120;
    let mut session = env.spawn(&["--permission-mode", "read-only"]);
    common::expect_input_line_cleared(&session, env.timeout(), "input ready");
    session.send(&prompt).unwrap();
    common::expect_screen_rows_settled(
        &session,
        |screen| screen.contains("PROSE_CONTROL"),
        env.timeout(),
        "prompt typed",
    );
    let marker = common::turn_status_marker(&session);
    // Discard what is already drawn: an empty match consumes it all.
    session.expect_within("(?s).*", Duration::ZERO).unwrap();
    session.send("\r").unwrap();
    common::expect_turn_complete_after(&session, &marker, budget, "streamed reply");
    let drawn = session.expect_within("(?s).*", Duration::ZERO).unwrap();
    let frames = drawn.matches(FRAME).count();
    println!("{frames} frames for {CHUNKS} chunks");
    assert!(
        frames <= CHUNKS * 5 / 4,
        "{frames} frames for {CHUNKS} chunks"
    );
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}
