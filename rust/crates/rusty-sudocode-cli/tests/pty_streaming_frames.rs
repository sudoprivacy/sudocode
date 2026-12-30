//! What a streaming reply costs to draw.

mod common;

use std::time::{Duration, Instant};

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
    let root = env.workspace_root();
    let ready = root.join("stream-ready");
    let release = root.join("stream-release");
    let line = |index| format!("row {index:03}\n");
    let document: String = (0..CHUNKS).map(line).collect();
    let prompt = common::terminal_host::prose_prompt(
        &env,
        &document,
        serde_json::json!({
            "chunk_chars": line(0).chars().count(), "delay_ms": CHUNK_INTERVAL_MS,
            "start_ready": ready, "start_release": release,
        }),
    );
    let budget = env.timeout() + Duration::from_millis(CHUNK_INTERVAL_MS * CHUNKS as u64);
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
    let deadline = Instant::now() + budget;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    session.send("\r").unwrap();
    // The spinner legitimately draws while waiting for the provider. Drain
    // those frames with the first delta held, then measure through the last
    // visible row before the provider can finish the turn.
    common::expect_screen(
        &session,
        |_| ready.exists(),
        remaining(),
        "stream connected",
    );
    session.expect_within("(?s).*", Duration::ZERO).unwrap();
    std::fs::write(release, "go").unwrap();
    let last = line(CHUNKS - 1);
    common::expect_screen(
        &session,
        |screen| screen.contains(last.trim_end()),
        remaining(),
        "last streamed row",
    );
    let drawn = session.expect_within("(?s).*", Duration::ZERO).unwrap();
    std::fs::write(root.join("prose-release"), "go").unwrap();
    common::expect_turn_complete_after(&session, &marker, remaining(), "streamed reply");
    let frames = drawn.matches(FRAME).count();
    println!("{frames} frames for {CHUNKS} chunks");
    assert!(
        (1..=CHUNKS * 5 / 4).contains(&frames),
        "{frames} frames for {CHUNKS} chunks"
    );
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}
