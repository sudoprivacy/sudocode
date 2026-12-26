//! A terminal that cannot take more output yet slows the screen down. It must
//! not stop it.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

/// Everyone who holds a terminal shares its non-blocking flag, so a program
/// that ran earlier can leave it set. Each frame longer than the terminal's
/// buffer then meets a write that would block.
#[test]
fn a_non_blocking_terminal_keeps_drawing_turns() {
    let env = common::TestEnv::new("busy-terminal");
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
    let budget = if env.is_live() {
        common::LIVE_TURN_BUDGET
    } else {
        env.timeout()
    };
    let prompt = env.prompt(
        "Write a table and a list about three programming languages.",
        "markdown_rendering_showcase",
    );
    for turn in ["first turn", "second turn"] {
        common::run_turn(&mut session, &prompt, budget, turn);
    }
    session.send("/exit\r").unwrap();
    session.set_default_timeout(Duration::from_secs(15));
    assert_eq!(session.expect_eof().expect("the session exits"), 0);
}
