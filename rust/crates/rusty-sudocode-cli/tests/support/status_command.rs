//! One `/status` command and its own report.

use std::time::Duration;

use pty_expect::PtySession;

use super::common;

/// Run `/status` and return once this command's report is written and the
/// prompt is back.
///
/// The screen cannot say which command a report answers. While this one waits
/// its turn the previous report is still there, above an input line that Enter
/// has just cleared, and it stays still for as long as the command takes to
/// start. A caller that takes it for the answer sends its next `/status` before
/// this one is served. A polling caller then queues commands faster than the
/// session answers them, and an `/exit` typed afterwards waits behind them all.
///
/// The byte stream can say. Earlier output is discarded once the command is
/// visibly typed, and "Peers" is written by the report, never by a repaint of
/// the input or footer.
pub fn run(session: &mut PtySession, budget: Duration) {
    session.send("/status").unwrap();
    common::expect_screen_settled(
        session,
        |screen| common::input_line_of(screen) == "/status",
        budget,
        "status command typed",
    );
    session.expect("(?s).*").unwrap();
    session.send("\r").unwrap();
    let budget = common::at_least(budget);
    session.expect_within("Peers", budget).unwrap();
    session.expect_within("❯", budget).unwrap();
}
