use std::time::Duration;

use pty_expect::PtySession;

/// The queue overlay can clear a frame before the prompt reaches scrollback.
/// Compare the first occurrences once both are visible in the same frame.
pub fn expect_chat_after_report(terminal: &PtySession, chat: &str, timeout: Duration) {
    const REPORT: &str = "Estimated tokens";
    let screen = crate::common::expect_screen(
        terminal,
        |view| view.contains(REPORT) && view.contains(chat) && !view.contains("queued: "),
        timeout,
        "the compaction report and subsequent chat are visible with an empty queue",
    );
    assert!(
        screen.find(chat).unwrap() > screen.find(REPORT).unwrap(),
        "the queued chat must follow the compaction report:\n{screen}"
    );
}
