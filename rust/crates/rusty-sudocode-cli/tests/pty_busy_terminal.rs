//! A terminal that cannot take more output yet slows the screen down. It must
//! not stop it.
#![cfg(unix)]

mod common;

use std::fmt::Write;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

/// Everyone who holds a terminal shares its non-blocking flag, so a program
/// that ran earlier can leave it set. Each frame longer than the terminal's
/// buffer then meets a write that would block.
#[test]
fn a_non_blocking_terminal_keeps_drawing_turns() {
    let env = common::TestEnv::new_mock("busy-terminal");
    let launcher = env.workspace_root().join("launch-non-blocking");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec perl -MFcntl -e 'fcntl(STDOUT, F_SETFL, fcntl(STDOUT, F_GETFL, 0) | O_NONBLOCK) or die $!; exec {{$ARGV[0]}} @ARGV or die $!' '{}' \"$@\"\n",
            env.binary_path().display()
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let backend = env.backend_args();
    let mut args: Vec<&str> = backend.iter().map(String::as_str).collect();
    args.extend(["--permission-mode", "read-only"]);
    let mut session = env.spawn_binary_with_env(&launcher, &args, &[]);
    // Far more than any terminal buffers, and enough lines to become history.
    let mut document = String::new();
    for row in 0..5000 {
        writeln!(
            document,
            "row {row:04} of a reply longer than the terminal holds"
        )
        .unwrap();
    }
    let prompt = common::terminal_host::prose_prompt(
        &env,
        &document,
        serde_json::json!({
            "chunk_chars": 1024, "delay_ms": 5, "ready": null, "release": null,
        }),
    );
    common::expect_input_line_cleared(&session, env.timeout(), "input ready");
    session.send(&prompt).unwrap();
    common::expect_screen_rows_settled(
        &session,
        |screen| screen.contains("PROSE_CONTROL"),
        env.timeout(),
        "prompt typed",
    );
    let marker = common::turn_status_marker(&session);
    session.send("\r").unwrap();
    // The reader needs the screen that this holds, so the terminal fills up.
    session.render(|_| std::thread::sleep(Duration::from_secs(3)));
    common::expect_turn_complete_after(
        &session,
        &marker,
        env.timeout() + Duration::from_secs(30),
        "the reply finishes once the terminal is read again",
    );
    session.send("/exit\r").unwrap();
    session.set_default_timeout(Duration::from_secs(15));
    assert_eq!(session.expect_eof().expect("the session exits"), 0);
}
