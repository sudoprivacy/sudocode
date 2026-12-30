//! PTY test: a provider retry is visible while it is happening.
//!
//! When the provider answers 429 or 5xx the transport backs off and tries
//! again. From the outside that is indistinguishable from a slow model —
//! several seconds of nothing, possibly repeatedly — so the retry has to say
//! so. `⟳ retry 1/8 — 429: slow down` is the whole feature.
//!
//! **Why this test exists.** This regressed once already and nothing caught
//! it. Before the engine/renderer split, the CLI owned its own `ApiClient` and
//! implemented the transport's `RetryNotifier` directly, driving the spinner.
//! The split deleted that client — correctly, the renderer must not name `api`
//! — but the replacement was never wired: `RetryNotifier` had no implementor
//! anywhere and `SpinnerRef::set_retry` had no callers. The feature had been
//! documented as "cannot be reliably triggered in automated tests — requires a
//! specific proxy error", so nothing was watching. The mock can produce that
//! specific proxy error, which is what makes this testable at all.
//!
//! ```bash
//! cargo test --test pty_retry_visibility
//! ```

mod common;

use std::time::Duration;

use common::TestEnv;

/// The transport retries a 429 and says so on the terminal, then the turn
/// completes normally.
///
/// The mock answers the first request 429 and the second normally, so this
/// exercises the real retry loop in `HttpTransport` — backoff included — not a
/// synthesised event.
#[test]
fn provider_retry_is_reported_then_the_turn_completes() {
    let env = TestEnv::new("retry-visibility");
    if !env.is_mock() {
        eprintln!(
            "skipping provider_retry_is_reported_then_the_turn_completes: \
             needs the mock's scripted 429 (a live provider will not \
             rate-limit on cue)"
        );
        return;
    }

    let prompt = env.prompt("Say hello", "retry_then_succeed");
    let mut sess = env.spawn(&["--permission-mode", "read-only", &prompt]);
    // The first backoff is a second plus jitter, and the turn still has to
    // finish after it.
    sess.set_default_timeout(common::at_least(Duration::from_mins(1)));

    // Named as the user sees it: which attempt, out of how many, and why.
    // Matched as one line so a report that lost the reason — the only part
    // that says whether to wait or to go fix something — fails here.
    sess.expect(r"retry 1/8 .* 429").unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("the retry should be reported: {e}\nPTY screen:\n{screen}");
    });

    // And the retry actually retried: the turn produces its answer.
    sess.expect("(?i)hello").unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("the turn should complete after the retry: {e}\nPTY screen:\n{screen}");
    });

    let exit = sess.expect_eof().unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("exit: {e}\nPTY screen:\n{screen}");
    });
    assert_eq!(exit, 0, "a retried turn should still exit 0; got {exit}");
}

/// A turn that never hits a retry says nothing about retries.
///
/// Without this the test above would pass against a build that printed the
/// line unconditionally, which would be its own bug — every turn in every
/// session gaining a line about a retry that did not happen.
#[test]
fn a_turn_without_retries_reports_none() {
    let env = TestEnv::new("retry-visibility-absent");
    if !env.is_mock() {
        eprintln!("skipping a_turn_without_retries_reports_none: mock-only");
        return;
    }

    let prompt = env.prompt("Say hello", "streaming_text");
    let mut sess = env.spawn(&["--permission-mode", "read-only", &prompt]);
    sess.set_default_timeout(common::at_least(Duration::from_mins(1)));

    let exit = sess.expect_eof().unwrap_or_else(|e| {
        let screen = sess.render(common::screen_contents);
        panic!("exit: {e}\nPTY screen:\n{screen}");
    });
    assert_eq!(exit, 0);

    let screen = sess.render(common::screen_contents);
    assert!(
        !screen.contains("retry"),
        "nothing was retried, so nothing should mention a retry; PTY screen:\n{screen}"
    );
}

/// A dropped TLS handshake must be distinguishable from a model retry.
#[test]
fn waiting_for_network_is_visible_and_cancellable() {
    use std::io::Read;
    use std::net::TcpListener;

    let env = TestEnv::new("retry-offline");
    if !env.is_mock() {
        return;
    }
    let workspace = common::HarnessWorkspace::new("tls-peer");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    workspace.write_mock_config(&format!("https://{}", listener.local_addr().unwrap()));
    let mut session = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[(
            "SUDO_CODE_CONFIG_HOME",
            workspace.config_home.to_str().unwrap(),
        )],
    );
    // Drop the complete TLS ClientHello. No request content crosses the wire.
    listener.set_nonblocking(true).unwrap();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let peer = std::thread::spawn(move || loop {
        match listener.accept() {
            Ok((mut sock, _)) => {
                sock.set_nonblocking(false).unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut header = [0; 5];
                sock.read_exact(&mut header).unwrap();
                assert_eq!(header[0], 22);
                let size = u16::from_be_bytes([header[3], header[4]]);
                sock.read_exact(&mut vec![0; usize::from(size)]).unwrap();
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if !matches!(
                    stopped.recv_timeout(Duration::from_millis(20)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            Err(err) => panic!("accept: {err}"),
        }
    });
    common::expect_input_line_cleared(&session, common::DEFAULT_TIMEOUT, "initial prompt");
    session.send("say hello").unwrap();
    common::expect_input_line(
        &session,
        "say hello",
        common::DEFAULT_TIMEOUT,
        "prompt arrived",
    );
    session.send("\r").unwrap();
    session.expect("Waiting for network").unwrap();
    session.send("\x1b").unwrap();
    session.expect("(?i)cancelled").unwrap();
    common::expect_input_line_cleared(&session, common::DEFAULT_TIMEOUT, "back at prompt");
    session.send("/exit").unwrap();
    common::expect_input_line(&session, "/exit", common::DEFAULT_TIMEOUT, "exit command");
    session.send("\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
    drop(stop);
    peer.join().unwrap();
}
