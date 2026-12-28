//! Shared native PTY fixtures. Caller modules supply their lazy executable resolver.
#![allow(dead_code)] // each test file uses a subset

mod native_fixtures;
pub use native_fixtures::{verify_owned_runtime_process, DirectoryReadFault};

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mock_anthropic_service::{MockAnthropicService, SCENARIO_PREFIX};
use pty_expect::{PtySession, Result};
// The harness must resolve the config home exactly as the binary it spawns
// does. It used to carry its own copy, which omitted the Windows
// `USERPROFILE` fallback — so with `HOME` unset the two disagreed and the
// harness seeded credentials into a directory the child never read.
use runtime::config::default_config_home;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Keep both `Screen` lifetimes late-bound for `PtySession::render` callbacks.
#[must_use]
pub fn screen_contents(screen: &pty_expect::Screen<'_>) -> String {
    let contents = screen.contents();
    let shaded = shaded_boundary_rows(screen);
    if !shaded.contains(&true) {
        return contents;
    }
    let raw = screen.raw();
    let rule = "─".repeat(usize::from(raw.size().1));
    let mut lines: Vec<String> = contents.split('\n').map(str::to_owned).collect();
    let mut line = 0;
    for (row, is_shaded) in (0..raw.size().0).zip(shaded) {
        // `contents()` starts a new line after every row that did not wrap.
        let continues = row > 0 && raw.row_wrapped(row - 1);
        if row > 0 && !continues {
            line += 1;
        }
        let stands_alone = !continues && !raw.row_wrapped(row);
        if is_shaded && stands_alone {
            if let Some(text) = lines.get_mut(line).filter(|text| text.trim().is_empty()) {
                text.clone_from(&rule);
            }
        }
    }
    lines.join("\n")
}

/// Rows that read as the editor's separator lines. The editor's shade
/// replaces those lines with rows painted in the surface colour, so a row
/// painted edge to edge in one non-default background and holding no text
/// projects as the full-width rule tests have always located the editor by.
/// Colour assertions read raw cells and are unaffected.
fn shaded_boundary_rows(screen: &pty_expect::Screen<'_>) -> Vec<bool> {
    let raw = screen.raw();
    let (rows, cols) = raw.size();
    (0..rows)
        .map(|row| {
            let mut background = None;
            (0..cols).all(|col| {
                raw.cell(row, col).is_some_and(|cell| {
                    let color = format!("{:?}", cell.bgcolor());
                    cell.contents().trim().is_empty()
                        && color != "Default"
                        && *background.get_or_insert_with(|| color.clone()) == color
                })
            })
        })
        .collect()
}

/// Preserve physical row boundaries for assertions about inline UI layout.
/// `contents()` joins soft-wrapped rows, including a full-width rule followed
/// by a question header in `ConPTY`. Transcript assertions still use that view.
/// Shaded editor boundaries read as rules, as in [`screen_contents`].
#[must_use]
pub fn screen_rows(screen: &pty_expect::Screen<'_>) -> String {
    let rule = "─".repeat(usize::from(screen.raw().size().1));
    screen
        .raw()
        .rows(0, screen.raw().size().1)
        .zip(shaded_boundary_rows(screen))
        .map(|(text, is_shaded)| if is_shaded { rule.clone() } else { text })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Find a persisted session transcript below a fixture's session store.
#[must_use]
pub fn find_session_transcript(dir: &std::path::Path) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = find_session_transcript(&path) {
                return Some(found);
            }
        } else if path
            .file_name()
            .is_some_and(|name| name == "transcript.jsonl")
        {
            return Some(path);
        }
    }
    None
}

/// Prefix for every `sh -c` line the harness builds, so `scode` receives its
/// argv verbatim.
///
/// The harness drives `scode` through `sh`, which on Windows is Git Bash. Its
/// MSYS runtime rewrites arguments that *look* like POSIX paths into Windows
/// ones before handing them to a native binary, so a slash command argument —
/// `/session`, `/export`, `/undo`, `/compact` — arrives as
/// `C:/Program Files/Git/session`. `scode` then rejects it ("--resume trailing
/// arguments must be slash commands") and the test times out waiting for output
/// that was never going to come. The conversion is done by the *spawning* shell
/// based on its own environment, so it has to be exported here rather than
/// passed through the `/usr/bin/env` prefix that follows.
///
/// Inert on Linux and macOS, where the variables mean nothing.
const MSYS_ARGV_PASSTHROUGH: &str = "export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*';";

/// Watchdog for functional PTY operations, not a performance threshold.
/// Fresh macOS executables can spend over 16 seconds before entering `main`,
/// including the replacement image in self-update. Performance gates measure
/// startup and input latency separately; their thresholds remain unchanged.
#[cfg(target_os = "macos")]
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Windows cold launches can also include executable scanning.
#[cfg(windows)]
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(not(any(windows, target_os = "macos")))]
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Live-mode timeout — real API calls can take a few seconds.
pub const LIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// A wait, never shorter than this platform's floor.
///
/// [`DEFAULT_TIMEOUT`] accounts for platform-specific process startup delays,
/// and a test that hardcodes fewer seconds silently opts out of it — the
/// calibration is there precisely for the runner it then fails on. Of the four
/// `pty_resume` tests, the two asking for 10s and 5s were the two that failed on
/// a Windows runner while their 15s siblings passed in the same run, same load.
///
/// Asking for MORE is a real statement (a live API turn, a long build) and is
/// kept. Asking for less is not an assertion about the product — nothing checks
/// that a prompt appears within five seconds — so it is raised to the floor.
#[must_use]
pub const fn at_least(wait: Duration) -> Duration {
    if wait.as_secs() < DEFAULT_TIMEOUT.as_secs() {
        DEFAULT_TIMEOUT
    } else {
        wait
    }
}

/// The REPL's input-line marker. The footer and banner never carry it, so a
/// line containing it is the line the user types on.
const PROMPT_MARKER: &str = "\u{276f}";

/// How often a screen wait re-reads the rendered screen.
///
/// One constant because every screen wait below is the same loop; three
/// hand-rolled copies meant three different definitions of "promptly".
const SCREEN_POLL: Duration = Duration::from_millis(25);

/// Consecutive identical renders that count as "the screen stopped changing".
const SETTLE_POLLS: u32 = 4;

/// Block until the RENDERED SCREEN satisfies `pred`, and return that screen.
///
/// **This, not `expect()`, is how you wait for anything the CHROME draws** — the
/// status line, a separator, the footer, a todo panel, the input line.
///
/// `expect()` matches the unconsumed PTY BYTE STREAM and advances a forward-only
/// cursor past each match. That is exactly right for append-only output (model
/// text, tool results) and quietly wrong for chrome. iocraft redraws on every
/// change, so whether a chrome pattern sits in the stream AFTER your cursor is a
/// fact about redraw timing, not about the product: match the status line first
/// and the separator you then wait for may never be re-emitted, because nothing
/// happened to trigger another redraw. A bigger budget cannot rescue that wait —
/// it is waiting for bytes that are not coming — which is why
/// `bash_turn_uses_crlf_and_does_not_staircase` timed out at 30s on CI while
/// every assertion before it in the same test passed.
///
/// The screen has no such ordering: it is the current state, so "does it show X"
/// is the question the test actually means.
///
/// # Panics
/// When `pred` is not satisfied within `budget`; the message carries `context`
/// and the rendered screen — which `expect()`'s `Error::Timeout` cannot, so a
/// timeout here says what the terminal was actually showing.
pub fn expect_screen<F>(sess: &PtySession, pred: F, budget: Duration, context: &str) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_view(sess, pred, budget, context, screen_contents)
}

/// Wait for a layout predicate without joining soft-wrapped physical rows.
pub fn expect_screen_rows<F>(sess: &PtySession, pred: F, budget: Duration, context: &str) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_view(sess, pred, budget, context, screen_rows)
}

/// Retain physical rows and cells together without requiring animation to stop.
pub fn expect_screen_rows_snapshot<F, C, T>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
    capture: C,
) -> (String, T)
where
    F: Fn(&str) -> bool,
    C: Fn(&pty_expect::Screen<'_>) -> T,
{
    let deadline = Instant::now() + at_least(budget);
    expect_screen_observation_before(sess, pred, deadline, budget, context, |screen| {
        (screen_rows(screen), capture(screen))
    })
}

fn expect_screen_view<F>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
    contents: fn(&pty_expect::Screen<'_>) -> String,
) -> String
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + at_least(budget);
    expect_screen_before_view(sess, pred, deadline, budget, context, contents)
}

fn expect_screen_before_view<F>(
    sess: &PtySession,
    pred: F,
    deadline: Instant,
    budget: Duration,
    context: &str,
    contents: fn(&pty_expect::Screen<'_>) -> String,
) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_observation_before(sess, pred, deadline, budget, context, |screen| {
        (contents(screen), ())
    })
    .0
}

fn expect_screen_observation_before<F, O, T>(
    sess: &PtySession,
    pred: F,
    deadline: Instant,
    budget: Duration,
    context: &str,
    observe: O,
) -> (String, T)
where
    F: Fn(&str) -> bool,
    O: Fn(&pty_expect::Screen<'_>) -> (String, T),
{
    loop {
        let (screen, observation) = sess.render(&observe);
        if pred(&screen) {
            return (screen, observation);
        }
        assert!(
            Instant::now() < deadline,
            "{context}: the screen never satisfied the wait within {budget:?}\nPTY:\n{screen}"
        );
        std::thread::sleep(SCREEN_POLL);
    }
}

/// Block until the screen satisfies `pred` AND has stopped changing.
///
/// For assertions that COUNT things ("exactly one status line after a resize"):
/// mid-repaint the old and new rows can both be on screen, so a count taken
/// between frames is a race. `pred` first, stillness second — stillness alone is
/// not enough, because a screen that has not started drawing yet is also still.
///
/// # Panics
/// When the screen never satisfied `pred`, or never settled, within `budget`;
/// the message says which, and carries the rendered screen.
pub fn expect_screen_settled<F>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_settled_view(sess, pred, budget, context, screen_contents)
}

/// Wait for stable physical rows with the same deadline and settling contract.
pub fn expect_screen_rows_settled<F>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_settled_view(sess, pred, budget, context, screen_rows)
}

/// Return settled physical rows and owned data from the same observation.
/// Capturing under the parser lock keeps later cell/style assertions from
/// reading a new partial repaint after the text predicate already succeeded.
pub fn expect_screen_rows_settled_snapshot<F, C, T>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
    capture: C,
) -> (String, T)
where
    F: Fn(&str) -> bool,
    C: Fn(&pty_expect::Screen<'_>) -> T,
{
    let deadline = Instant::now() + at_least(budget);
    expect_screen_observation_settled_before(
        sess,
        |view| ScreenStabilityKey::WholeScreen {
            is_satisfied: pred(view),
        },
        deadline,
        budget,
        context,
        |screen| (screen_rows(screen), capture(screen)),
    )
}

/// Retain one observation while only the selected region must stop changing.
/// Region selection runs outside the parser lock, like other wait predicates.
pub fn expect_screen_rows_region_settled_snapshot<F, C, T>(
    sess: &PtySession,
    region: F,
    budget: Duration,
    context: &str,
    capture: C,
) -> (String, T)
where
    F: Fn(&str) -> Option<String>,
    C: Fn(&pty_expect::Screen<'_>) -> T,
{
    let deadline = Instant::now() + at_least(budget);
    expect_screen_observation_settled_before(
        sess,
        |view| ScreenStabilityKey::Region(region(view)),
        deadline,
        budget,
        context,
        |screen| (screen_rows(screen), capture(screen)),
    )
}

fn expect_screen_settled_view<F>(
    sess: &PtySession,
    pred: F,
    budget: Duration,
    context: &str,
    contents: fn(&pty_expect::Screen<'_>) -> String,
) -> String
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + at_least(budget);
    expect_screen_settled_before_view(sess, pred, deadline, budget, context, contents)
}

fn expect_screen_settled_before_view<F>(
    sess: &PtySession,
    pred: F,
    deadline: Instant,
    budget: Duration,
    context: &str,
    contents: fn(&pty_expect::Screen<'_>) -> String,
) -> String
where
    F: Fn(&str) -> bool,
{
    expect_screen_observation_settled_before(
        sess,
        |view| ScreenStabilityKey::WholeScreen {
            is_satisfied: pred(view),
        },
        deadline,
        budget,
        context,
        |screen| (contents(screen), ()),
    )
    .0
}

enum ScreenStabilityKey {
    WholeScreen { is_satisfied: bool },
    Region(Option<String>),
}

fn expect_screen_observation_settled_before<F, O, T>(
    sess: &PtySession,
    stability: F,
    deadline: Instant,
    budget: Duration,
    context: &str,
    observe: O,
) -> (String, T)
where
    F: Fn(&str) -> ScreenStabilityKey,
    O: Fn(&pty_expect::Screen<'_>) -> (String, T),
{
    let mut previous: Option<String> = None;
    let mut stable = 0u32;
    let mut satisfied = false;
    loop {
        let (screen, observation) = sess.render(&observe);
        let key = stability(&screen);
        let (is_satisfied, current) = match &key {
            ScreenStabilityKey::WholeScreen { is_satisfied } => {
                (*is_satisfied, Some(screen.as_str()))
            }
            ScreenStabilityKey::Region(value) => (value.is_some(), value.as_deref()),
        };
        if is_satisfied {
            satisfied = true;
            if previous.as_deref() == current {
                stable += 1;
                if stable >= SETTLE_POLLS {
                    return (screen, observation);
                }
            } else {
                stable = 0;
            }
        } else {
            stable = 0;
        }
        if Instant::now() >= deadline {
            let unmet = if satisfied {
                "the wait was satisfied but the screen kept changing"
            } else {
                "the screen never satisfied the wait"
            };
            panic!("{context}: {unmet} after {budget:?}\nPTY:\n{screen}");
        }
        previous = match key {
            ScreenStabilityKey::WholeScreen { .. } => Some(screen),
            ScreenStabilityKey::Region(value) => value,
        };
        std::thread::sleep(SCREEN_POLL);
    }
}

/// Block until the REPL's input line shows `text`, then return.
///
/// Use this — not `expect()` — to prove that typed characters landed.
/// `expect()` matches the unconsumed PTY BYTE STREAM, and iocraft redraws the
/// whole screen whenever anything changes, so every redraw re-emits the
/// permanent footer: `… /help for commands · /exit to quit …`. A stream match
/// on `/exit` is therefore satisfied by chrome that was already on screen
/// before a single character was typed, and the redraw that satisfies it need
/// not have anything to do with the keystrokes — the Ctrl-C hint expiring
/// three seconds later is enough.
///
/// What follows such a guard is an Enter racing an input line that may still
/// be empty. Enter on an empty line submits nothing, so the REPL stays up and
/// the test learns about it only when its exit budget runs out, with a screen
/// showing a bare prompt and no clue why. Reading the prompt line off the
/// RENDERED SCREEN is what actually proves the characters arrived.
///
/// # Panics
/// When the input line has not shown `text` within `budget`; the message
/// carries `context` and the rendered screen.
pub fn expect_input_line(sess: &PtySession, text: &str, budget: Duration, context: &str) {
    // The LIVE input row only — `input_line_of` takes the lowest row that carries
    // the marker. Scanning every marker-bearing row would also match a replayed
    // history line, and on `--resume` it matched typed characters that had landed
    // IN the transcript rather than on the input line, which is the bug this
    // narrowing exists to catch rather than confirm.
    expect_screen(
        sess,
        |screen| input_line_of(screen).contains(text),
        budget,
        &format!("{context}: the input line never showed {text:?}"),
    );
}

/// Preserve the original failure and the terminal wire when input ownership fails.
pub fn expect_input_line_with_wire_trace(
    sess: &mut PtySession,
    text: &str,
    budget: Duration,
    context: &str,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        expect_input_line(sess, text, budget, context);
    }));
    if let Err(error) = result {
        let geometry = sess.render(|screen| {
            (
                screen.size(),
                screen.cursor(),
                screen.raw().rows(0, screen.size().1).collect::<Vec<_>>(),
            )
        });
        // An empty-capable match reads already delivered bytes immediately;
        // it adds no wait or retry and runs only after the original failure.
        let wire = sess.expect_within("(?s).*", Duration::ZERO);
        eprintln!("PTY input failure geometry: {geometry:?}\nPTY wire: {wire:?}");
        std::panic::resume_unwind(error);
    }
}

/// What the REPL's input buffer holds: the text after the last prompt marker on
/// the lowest screen row carrying one.
///
/// Distinct from [`expect_input_line`], which asks the looser question "did
/// these characters appear on some prompt row" and is satisfied by a submitted
/// line still sitting in the transcript. This answers "what is in the buffer
/// NOW", which is the only way to observe the buffer being *empty*.
///
/// Matches the marker anywhere on the row rather than at its start: whenever the
/// chrome rule above the input fills the terminal width exactly, the input
/// shares that row and it reads `────…────❯ abc!`.
#[must_use]
pub fn input_line_of(screen: &str) -> String {
    input_after_prompt(screen)
        .and_then(|input| input.lines().next())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The live editor starts after the last prompt; chrome geometry differs
/// between rustyline and iocraft and cannot define whether input arrived.
fn input_after_prompt(screen: &str) -> Option<&str> {
    screen.rsplit_once(PROMPT_MARKER).map(|(_, input)| input)
}

/// Current `InputSlot` and `FooterSlot`, excluding obsolete UI that an extreme
/// resize may have pushed into retained scrollback. Unlike `input_line_of`,
/// this also locates question, picker and size-warning bodies without a prompt.
/// Do not use it for duplicate-free resize assertions: those must inspect the
/// entire terminal buffer, including any stale rows.
#[must_use]
pub fn input_and_footer_of(screen: &str) -> Option<String> {
    let rows: Vec<_> = screen.lines().collect();
    let start = input_and_footer_row_range(&rows)?.start;
    let mut area = Vec::with_capacity(rows.len() - start);
    let first = rows[start].trim_start_matches('─');
    if !first.is_empty() {
        area.push(first);
    }
    area.extend_from_slice(&rows[start + 1..]);
    Some(area.join("\n"))
}

/// Physical row coordinates of the current input/footer area, including its
/// opening rule. Share this boundary with text projections when inspecting
/// raw cells; retained history must not supply the current panel's borders.
#[must_use]
pub fn input_and_footer_row_range(rows: &[&str]) -> Option<std::ops::Range<usize>> {
    // The vt100 test parser can retain the next slot on the same physical row
    // as a full-width rule. Recognize the rule prefix without discarding it.
    let is_separator = |row: &&str| row.starts_with("──");
    let end = rows.iter().rposition(is_separator)?;
    let start = rows[..end].iter().rposition(is_separator)?;
    Some(start..rows.len())
}

/// The model live mode grades its assertions against.
///
/// See the `Backend::Live` arm of [`TestEnv::spawn_with_env`] for why it is
/// pinned and why the pin is overridable.
#[must_use]
pub fn live_model() -> String {
    std::env::var("SCODE_LIVE_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "sonnet".to_string())
}

/// The last `chars` characters of the rendered screen, for a panic message.
///
/// Taken from the end because a PTY failure is almost always explained by what
/// was on screen last, and the full buffer buries it. Counted in `chars` rather
/// than bytes so a box-drawing glyph cannot be split mid-codepoint.
#[must_use]
pub fn screen_tail(sess: &PtySession, chars: usize) -> String {
    let screen = sess.render(screen_contents);
    let tail: String = screen.chars().rev().take(chars).collect();
    tail.chars().rev().collect()
}

/// Block until the REPL's input buffer is observably EMPTY.
///
/// The guard to use after anything that clears the line — Ctrl-C, Ctrl-U —
/// before typing again. Clearing is not instantaneous with respect to the
/// keyboard: Ctrl-C's handler emits the footer hint and clears `input_value` in
/// the same pass, but the frame carrying the hint can reach the PTY before the
/// cleared buffer is observable. Characters typed into that window are inserted
/// by `TextInput` and then wiped, so they never appear at all — which reads as
/// keystrokes vanishing rather than as a race.
///
/// `expect_input_line(sess, "", …)` does NOT express this: `contains("")` is
/// always true, so it returns the moment any prompt row exists and waits for
/// nothing.
///
/// # Panics
/// When the buffer has not gone empty within `budget`; the message carries
/// `context`, what the buffer held, and the rendered screen.
/// Block until the REPL is genuinely ready: the input line is empty AND the
/// screen has stopped changing.
///
/// Emptiness alone is not readiness. On `--resume` the restored history is
/// replayed row by row, and the lowest prompt row reads empty both BEFORE the
/// replay starts and WHILE it is still painting — the replay then pushes the
/// input row further down. A caller that types into that window has its
/// characters land in the transcript instead of the input line: CI caught
/// exactly that, with `/exit` wedged onto a replayed history row
/// (`/exit❯ say hello world …`) and the submit that followed going nowhere, so
/// the child never exited and the test died 15s later on `<child exit>`.
/// Observed on `pty_resume.rs:132` on `main` before this helper was hardened.
///
/// So the screen must also hold still: `SETTLE_POLLS` consecutive identical
/// renders, which is what distinguishes "done painting" from "between rows".
///
/// # Panics
/// When the input line never emptied, or never settled, within `budget`; the
/// message says which and carries the rendered screen.
pub fn expect_input_line_cleared(sess: &PtySession, budget: Duration, context: &str) {
    expect_screen_settled(
        sess,
        // A process that has not painted its prompt yet also has an empty
        // screen. It must not accept keystrokes as a ready REPL.
        is_ready_for_input,
        budget,
        &format!("{context}: the input line never cleared"),
    );
}

/// `true` if the rendered screen contains `text`, ignoring terminal line wraps
/// and ordinary whitespace differences.
#[must_use]
pub fn screen_contains(screen: &str, text: &str) -> bool {
    compact_screen_text(screen).contains(&compact_screen_text(text))
}

fn compact_screen_text(value: &str) -> String {
    value.split_whitespace().collect()
}

/// How long a live turn may take before a gate calls it a failure.
///
/// Generous on purpose: a live turn that writes a file is a model call plus
/// tool use. Slowness is answered with a bigger budget, never with a looser
/// condition — a permissive gate turns a real miss into a green run.
pub const LIVE_TURN_BUDGET: Duration = Duration::from_mins(3);

/// The per-turn result line as `screen` currently reads it, or `""` when no
/// turn has completed yet.
///
/// The `ctx` segment alone is not a turn identity: two short turns can use the
/// same context-token count, so comparing it misclassifies a completed second
/// turn as the first. The result line's `turn N` counter advances for every
/// completed turn and is therefore the stable marker.
#[must_use]
pub fn turn_status_line(screen: &str) -> String {
    screen
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.contains("· turn "))
        .unwrap_or_default()
        .to_string()
}

/// Stable completed-turn identity, independent of line wrapping and details.
#[must_use]
pub fn turn_status_identity(screen: &str) -> String {
    let line = turn_status_line(screen);
    line.split_once("· turn ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .filter(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
        .unwrap_or_default()
        .to_owned()
}

/// Snapshot the completed-turn identity BEFORE submitting, for
/// [`expect_turn_complete_after`].
#[must_use]
pub fn turn_status_marker(sess: &PtySession) -> String {
    turn_status_identity(&sess.render(screen_contents))
}

/// Submit and complete one turn within a single deadline for readiness, input
/// acknowledgement, response completion and the final settled editor.
///
/// Capture the completed-turn marker after this acknowledgement, before Enter.
/// A marker read while resumed history is still painting can precede an old
/// result line and incorrectly identify that replay as a newly completed turn.
/// Match every typed character from the live prompt, using physical rows to
/// preserve wrapped drafts independently of either renderer's chrome layout.
pub fn run_turn(sess: &mut PtySession, text: &str, budget: Duration, context: &str) {
    assert!(!text.is_empty() && !text.contains(['\r', '\n']));
    let deadline = Instant::now() + budget;
    expect_input_line_cleared_before(sess, deadline, budget, context);
    sess.send(text).unwrap();
    expect_screen_before_view(
        sess,
        |screen| {
            input_after_prompt(screen).is_some_and(|input| {
                compact_screen_text(input).starts_with(&compact_screen_text(text))
            })
        },
        deadline,
        budget,
        &format!("{context}: the live editor did not acknowledge the submitted line"),
        screen_rows,
    );
    let marker = turn_status_marker(sess);
    sess.send("\r").unwrap();
    expect_turn_complete_before(sess, &marker, "", deadline, budget, context);
    expect_input_line_cleared_before(sess, deadline, budget, "turn completed");
}

fn is_ready_for_input(screen: &str) -> bool {
    screen.contains(PROMPT_MARKER) && input_line_of(screen).is_empty()
}

fn expect_input_line_cleared_before(
    sess: &PtySession,
    deadline: Instant,
    budget: Duration,
    context: &str,
) {
    expect_screen_settled_before_view(
        sess,
        is_ready_for_input,
        deadline,
        budget,
        &format!("{context}: the input line never cleared"),
        screen_contents,
    );
}

/// Block until the turn submitted after `marker` was taken has finished AND the
/// REPL is ready for input again.
///
/// Three conditions, each one present because leaving it out produced a real
/// failure:
///
/// * **A status line exists.** `expect("❯")` cannot stand in for it: the prompt
///   glyph is permanent chrome that iocraft re-emits on every redraw, so it
///   matches instantly and says nothing about the turn. Callers that leaned on
///   it read the filesystem before the model had written anything — the
///   regression recorded in #689 after #685 removed the status-line waits from
///   `pty_memory`.
/// * **Its turn counter differs from `marker`.** The result line stays on screen until the
///   next turn starts, so a presence check alone is satisfied by the PREVIOUS
///   turn's line and returns before this turn has run. Compare the counter,
///   since repainting or wrapping that same line can change its text without
///   another turn completing. Snapshotting rather than
///   waiting for the old line to vanish also keeps a turn that finishes before
///   the first poll from deadlocking the gate.
/// * **The input line is empty.** The status line can be printed before the
///   REPL re-arms its input row; a caller that sends the next thing in that
///   window loses the keystrokes, and the damage surfaces far away — `/exit`
///   never registers, the child never exits, and the test dies as
///   `clean exit: Timeout(15s, "<child exit>")`. Observed four times with
///   identical wording across `pty_cancel` and `pty_resume`, on ubuntu and on
///   macos. The readiness parse is the one [`expect_input_line_cleared`] uses.
///
/// # Panics
/// When no new turn completed, or the input line never came back empty, within
/// `budget`. The message says which condition was unmet and carries both the
/// marker and the screen.
pub fn expect_turn_complete_after(
    sess: &PtySession,
    marker: &str,
    budget: Duration,
    context: &str,
) {
    expect_turn_complete_with_input(sess, marker, "", budget, context);
}

/// The same fresh-turn/readiness contract while preserving an exact in-flight draft.
pub fn expect_turn_complete_with_input(
    sess: &PtySession,
    marker: &str,
    expected_input: &str,
    budget: Duration,
    context: &str,
) {
    let deadline = Instant::now() + budget;
    expect_turn_complete_before(sess, marker, expected_input, deadline, budget, context);
}

fn expect_turn_complete_before(
    sess: &PtySession,
    marker: &str,
    expected_input: &str,
    deadline: Instant,
    budget: Duration,
    context: &str,
) {
    loop {
        let screen = sess.render(screen_contents);
        let status = turn_status_line(&screen);
        let identity = turn_status_identity(&screen);
        let fresh = !identity.is_empty() && identity != marker;
        if fresh && screen.contains(PROMPT_MARKER) && input_line_of(&screen) == expected_input {
            return;
        }
        if Instant::now() >= deadline {
            let unmet = if fresh {
                "this turn finished but the input line did not restore the expected text"
            } else if status.is_empty() {
                "no per-turn status line ever appeared, so no turn ran"
            } else {
                "the completed turn counter still reads exactly as it did before the \
                 submit, so no NEW turn completed"
            };
            panic!(
                "{context}: {unmet} within {budget:?}\n\
                 marker before submit: {marker:?}\n\
                 status line now:      {status:?}\n\
                 PTY:\n{screen}"
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Host terminal hints scode reads to choose colours and features. A PTY test
/// declares its own terminal; inheriting these made results depend on the
/// developer's terminal (`COLORTERM=truecolor` turned indexed colours into RGB).
const HOST_TERMINAL_HINTS: &[&str] = &[
    "COLORTERM",
    "COLORFGBG",
    "TERM_PROGRAM",
    "TMUX",
    "VTE_VERSION",
    "WT_SESSION",
];

/// `cd` into `dir` and exec through `/usr/bin/env` without host config,
/// terminal hints or the host session's plan file, and with the startup
/// update check off; the caller appends the child's own variables and argv.
/// A `scode` session exports `SUDOCODE_PLAN_FILE` to everything it starts, so
/// a suite run from inside one would have every child read and write that
/// session's plan: parallel tests overwrite each other's saved plan before
/// reading it back.
fn exec_env_prefix(dir: &str) -> String {
    let mut cmd = format!(
        "cd {} && {MSYS_ARGV_PASSTHROUGH} exec /usr/bin/env -u SCODE_GLOBAL_CONFIG_DIR -u SCODE_PROJECT_CONFIG_DIR -u SUDOCODE_PLAN_FILE",
        shell_quote(dir)
    );
    for hint in HOST_TERMINAL_HINTS {
        write!(cmd, " -u {hint}").unwrap();
    }
    // A release build asks the network for a newer release when a session
    // starts and offers it at the next start, where a test that starts twice
    // would wait. A journey about updates turns the check on in its own
    // variables, which come later and win.
    cmd.push_str(" SCODE_CHECK_UPDATES=0");
    cmd
}

/// A throwaway config home under `parent`, seeded from the real one, for a
/// spawned `scode` that has no [`TestEnv`] to get one from.
///
/// Not every `scode` in the suite comes from `TestEnv`: a few files build their
/// own `Command` for read-only subcommands. Those inherit the environment,
/// which points at the developer's real `~/.nexus/sudocode` — and `scode`
/// writes there: `/config` with no section opens an interactive editor over
/// `settings.json` and `sudocode.json`. A live run was rewriting both
/// mid-suite, losing `auth_profile` and repointing every model at a different
/// proxy account, after which later tests billed an account the developer had
/// not selected and failed against a routing group it cannot reach — as
/// timeouts, with no mention of auth, moving between runs like flakes.
///
/// Per call, under the caller's own temp root, deliberately: these tests run in
/// parallel and `scode` writes into its config home, so a single shared
/// directory has them tripping over each other's files ("The directory is not
/// empty", os error 145). Rooting it in the test's own workspace also means it
/// is cleaned up with the rest of that test.
#[must_use]
pub fn throwaway_config_home(parent: &std::path::Path) -> PathBuf {
    let real = default_config_home();
    let dir = parent.join("scode-config-home");
    fs::create_dir_all(&dir).expect("throwaway config home should be created");
    if real.join("sudocode.json").exists() {
        copy_live_credentials(&real, &dir);
    }
    dir
}

// ──────────────────────────────────────────────────────────────────────
// Dual-mode test environment
// ──────────────────────────────────────────────────────────────────────

/// The backend a test runs against.
enum Backend {
    /// Deterministic mock — CI-safe, no API key required.
    Mock {
        _runtime: tokio::runtime::Runtime,
        server: MockAnthropicService,
        workspace: HarnessWorkspace,
    },
    /// Real API, via a *copy* of the user's credentials — see
    /// [`copy_live_credentials`]. Same shape as `Mock`: the config the child
    /// reads always lives inside the test's own workspace.
    Live { workspace: HarnessWorkspace },
}

/// **The single entry point for all PTY tests that talk to a model.**
///
/// Reads `SCODE_TEST_BACKEND` to pick mock or live, then owns the
/// mock server (if any), the temp workspace, and exposes helpers that
/// adapt prompts and spawn commands to the active backend.
///
/// ## Why this exists
///
/// A future contributor (human or AI) adding a PTY test MUST go
/// through `TestEnv` to get a `PtySession`. Because the struct
/// controls prompt construction and spawn args, both modes stay in
/// sync automatically — you cannot accidentally write a mock-only
/// test.
/// Process-wide mutex that serialises live-mode tests. Multiple scode
/// processes hitting the same API key concurrently causes rate-limit
/// failures. In mock mode this lock is never acquired — tests run in
/// parallel as usual.
static LIVE_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct TestEnv {
    backend: Backend,
    /// Retain one live-test permit until all of its participant fixtures close.
    live_guard: Option<Rc<std::sync::MutexGuard<'static, ()>>>,
    /// Resolve lazily in the caller test target, which owns `CARGO_BIN_EXE_scode`.
    binary_resolver: fn() -> PathBuf,
}

impl TestEnv {
    /// Create a new test environment.  Backend is chosen by
    /// `SCODE_TEST_BACKEND` (default: `mock`).
    pub fn new(label: &str, binary_resolver: fn() -> PathBuf) -> Self {
        let mode = std::env::var("SCODE_TEST_BACKEND").unwrap_or_else(|_| "mock".to_string());
        match mode.as_str() {
            "live" => Self::new_live(label, binary_resolver),
            _ => Self::new_mock(label, binary_resolver),
        }
    }

    /// Use an exact fixture when acceptance depends on byte counts or malformed input.
    pub fn new_mock(label: &str, binary_resolver: fn() -> PathBuf) -> Self {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let server = runtime
            .block_on(MockAnthropicService::spawn())
            .expect("mock server");
        let workspace = HarnessWorkspace::new(label);
        workspace.write_mock_config(&server.base_url());
        Self {
            backend: Backend::Mock {
                _runtime: runtime,
                server,
                workspace,
            },
            live_guard: None,
            binary_resolver,
        }
    }

    fn new_live(label: &str, binary_resolver: fn() -> PathBuf) -> Self {
        // Serialise live tests — rate-limit protection.
        let guard = LIVE_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::new_live_with_guard(label, Rc::new(guard), binary_resolver)
    }

    fn new_live_with_guard(
        label: &str,
        guard: Rc<std::sync::MutexGuard<'static, ()>>,
        binary_resolver: fn() -> PathBuf,
    ) -> Self {
        let real_config_home = default_config_home();
        assert!(
            real_config_home.join("sudocode.json").exists(),
            "SCODE_TEST_BACKEND=live but {}/sudocode.json not found",
            real_config_home.display()
        );
        let workspace = HarnessWorkspace::new(label);
        copy_live_credentials(&real_config_home, &workspace.config_home);
        Self {
            backend: Backend::Live { workspace },
            live_guard: Some(guard),
            binary_resolver,
        }
    }

    /// Create an independent participant in this test without reacquiring its permit.
    /// Each participant retains its own workspace, credentials and process state.
    #[must_use]
    pub fn peer(&self, label: &str) -> Self {
        match &self.live_guard {
            Some(guard) => Self::new_live_with_guard(label, Rc::clone(guard), self.binary_resolver),
            None => Self::new_mock(label, self.binary_resolver),
        }
    }

    /// `true` when running against the mock server (default / CI).
    #[must_use]
    pub fn is_mock(&self) -> bool {
        matches!(self.backend, Backend::Mock { .. })
    }

    /// `true` when running against a real API.
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, Backend::Live { .. })
    }

    /// Build a prompt string.
    ///
    /// - **Mock mode**: returns `"{natural_prompt} PARITY_SCENARIO:{scenario}"`
    ///   so the mock server can route to the right canned response.
    /// - **Live mode**: returns `natural_prompt` as-is.
    ///
    /// This is the key DRY mechanism — every test writes ONE natural
    /// prompt and ONE scenario name. The env adapts.
    #[must_use]
    pub fn prompt(&self, natural_prompt: &str, mock_scenario: &str) -> String {
        match &self.backend {
            Backend::Mock { .. } => {
                format!("{natural_prompt} {SCENARIO_PREFIX}{mock_scenario}")
            }
            Backend::Live { .. } => natural_prompt.to_string(),
        }
    }

    /// Keep a provider's large tool arguments out of the human input editor.
    /// The mock still sends the complete arguments over the actual SSE transport.
    /// Each prompt owns an immutable snapshot, including queued or replayed turns.
    pub fn tool_batch_prompt(&self, calls: &serde_json::Value) -> String {
        assert!(
            self.is_mock(),
            "tool batch fixture requires the protocol provider"
        );
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = self
            .workspace_root()
            .join(format!("tool-batch-{counter}.json"));
        std::fs::write(&path, serde_json::to_vec(calls).unwrap()).unwrap();
        self.prompt(
            &format!("TOOL_BATCH:{}", serde_json::json!({"calls_path":path})),
            "tool_concurrency",
        )
    }

    /// Resolve the executable using the original caller's binary contract.
    #[must_use]
    #[inline]
    pub fn binary_path(&self) -> PathBuf {
        (self.binary_resolver)()
    }

    /// Spawn `scode` under a PTY with the right auth, model, and
    /// config for the active backend.
    ///
    /// `extra_args` are appended after the backend-specific flags
    /// (e.g. `&["--permission-mode", "read-only", &prompt]`).
    pub fn spawn(&self, extra_args: &[&str]) -> PtySession {
        self.spawn_with_env(extra_args, &[])
    }

    /// Like [`spawn`] but with additional environment variables.
    pub fn spawn_with_env(&self, extra_args: &[&str], env_vars: &[(&str, &str)]) -> PtySession {
        self.spawn_with_initial_size(extra_args, env_vars, None, TerminalInput::Echoed)
    }

    /// Like [`spawn_with_env`], for a caller that exchanges protocol lines with
    /// the child instead of typing at it: the terminal does not echo what is sent.
    ///
    /// An echo is terminal output too. Once the terminal's queues are full
    /// (1024 bytes each on macOS) the kernel writes it between the bytes of the
    /// child's own lines, and no reader can take the two apart again.
    pub fn spawn_protocol_with_env(
        &self,
        extra_args: &[&str],
        env_vars: &[(&str, &str)],
    ) -> PtySession {
        self.spawn_with_initial_size(extra_args, env_vars, None, TerminalInput::Silent)
    }

    /// Establish initial geometry before the CLI can query or render it.
    /// Later live resizes remain explicit actions in the individual journeys.
    pub fn spawn_with_env_at_size(
        &self,
        extra_args: &[&str],
        env_vars: &[(&str, &str)],
        rows: u16,
        columns: u16,
    ) -> PtySession {
        self.spawn_with_initial_size(
            extra_args,
            env_vars,
            Some((rows, columns)),
            TerminalInput::Echoed,
        )
    }

    fn spawn_with_initial_size(
        &self,
        extra_args: &[&str],
        env_vars: &[(&str, &str)],
        initial_size: Option<(u16, u16)>,
        input: TerminalInput,
    ) -> PtySession {
        let backend_args = self.backend_args();
        let args: Vec<_> = backend_args
            .iter()
            .map(String::as_str)
            .chain(extra_args.iter().copied())
            .collect();
        let workspace = match &self.backend {
            Backend::Mock { workspace, .. } | Backend::Live { workspace } => workspace,
        };
        spawn_binary_with_workspace(
            workspace,
            None,
            &self.binary_path(),
            &args,
            self.timeout(),
            env_vars,
            initial_size,
            input,
        )
    }

    /// Share provider selection with wrappers that must run before the CLI.
    /// Mock mode pins sonnet and the isolated API key. Live mode retains the
    /// selected developer model/auth overrides without rewriting credentials.
    pub fn backend_args(&self) -> [String; 4] {
        let (auth, model) = match &self.backend {
            Backend::Mock { .. } => ("api-key".to_owned(), "sonnet".to_owned()),
            Backend::Live { .. } => (
                std::env::var("SCODE_LIVE_AUTH_MODE").unwrap_or_else(|_| "proxy".to_owned()),
                live_model(),
            ),
        };
        ["--auth".to_owned(), auth, "--model".to_owned(), model]
    }

    /// Launch a selected executable with exact arguments and the same workspace isolation.
    #[inline]
    pub fn spawn_binary_with_env(
        &self,
        binary: &std::path::Path,
        args: &[&str],
        env_vars: &[(&str, &str)],
    ) -> PtySession {
        let workspace = match &self.backend {
            Backend::Mock { workspace, .. } | Backend::Live { workspace } => workspace,
        };
        spawn_binary_with_workspace(
            workspace,
            None,
            binary,
            args,
            self.timeout(),
            env_vars,
            None,
            TerminalInput::Echoed,
        )
    }

    /// The workspace root (temp dir).  Useful for writing fixture
    /// files that tool calls will read.
    #[must_use]
    pub fn workspace_root(&self) -> &std::path::Path {
        match &self.backend {
            Backend::Mock { workspace, .. } | Backend::Live { workspace } => &workspace.root,
        }
    }

    /// Config home directory for the test environment (where settings.json / sudocode.json live).
    pub fn config_home(&self) -> &std::path::Path {
        match &self.backend {
            Backend::Mock { workspace, .. } | Backend::Live { workspace } => &workspace.config_home,
        }
    }

    /// Configure discovery for mock mode; live mode reads the real endpoint.
    pub fn set_model_catalog(&self, catalog: serde_json::Value) {
        if let Backend::Mock {
            _runtime: runtime,
            server,
            ..
        } = &self.backend
        {
            runtime.block_on(server.set_model_catalog(catalog));
        }
    }

    /// Fetch mock discovery before a one-shot command can consume capabilities.
    pub fn prime_model_catalog(&self) {
        if let Backend::Mock {
            _runtime: runtime,
            server,
            workspace,
        } = &self.backend
        {
            use runtime::model_discovery::{DiscoverySource, ModelCatalog};
            let catalog = ModelCatalog::open(
                &workspace.config_home,
                DiscoverySource {
                    models_url: format!("{}/v1/models", server.base_url()),
                    headers: [
                        ("x-api-key".into(), "test-pty-key".into()),
                        ("anthropic-version".into(), "2023-06-01".into()),
                    ]
                    .into_iter()
                    .collect(),
                },
            );
            runtime
                .block_on(catalog.refresh(true))
                .expect("prime mock catalog");
        }
    }

    /// How many `/v1/messages` requests the mock server captured.
    /// Panics in live mode — request counting is mock-only.
    pub fn captured_message_count(&self) -> usize {
        match &self.backend {
            Backend::Mock {
                _runtime: runtime,
                server,
                ..
            } => runtime
                .block_on(server.captured_requests())
                .iter()
                .filter(|r| r.path == "/v1/messages")
                .count(),
            Backend::Live { .. } => panic!("captured_message_count is mock-only"),
        }
    }

    /// Raw JSON bodies of every `/v1/messages` request the mock captured,
    /// in arrival order. Panics in live mode — capture is mock-only.
    pub fn captured_message_bodies(&self) -> Vec<String> {
        match &self.backend {
            Backend::Mock {
                _runtime: runtime,
                server,
                ..
            } => runtime
                .block_on(server.captured_requests())
                .iter()
                .filter(|r| r.path == "/v1/messages")
                .map(|r| r.raw_body.clone())
                .collect(),
            Backend::Live { .. } => panic!("captured_message_bodies is mock-only"),
        }
    }

    /// Appropriate `expect` timeout for the backend.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        if self.is_live() {
            LIVE_TIMEOUT
        } else {
            DEFAULT_TIMEOUT
        }
    }
}

// ──────────────────────────────────────────────────────────────────────
// Workspace + spawn helpers
// ──────────────────────────────────────────────────────────────────────

/// Isolated temp directory for a single PTY test.
pub struct HarnessWorkspace {
    pub root: PathBuf,
    pub config_home: PathBuf,
    pub home: PathBuf,
}

impl HarnessWorkspace {
    #[must_use]
    pub fn new(label: &str) -> Self {
        let root = unique_temp_dir(label);
        let config_home = root.join("config-home");
        let home = root.join("home");
        fs::create_dir_all(&root).expect("workspace root");
        fs::create_dir_all(&config_home).expect("config home");
        fs::create_dir_all(&home).expect("home");
        Self {
            root,
            config_home,
            home,
        }
    }

    /// Write `sudocode.json` pointing at a mock server.
    pub fn write_mock_config(&self, mock_base_url: &str) {
        let sample = runtime::SAMPLE_SUDOCODE_JSON
            .replace("https://api.anthropic.com", mock_base_url)
            .replace("<YOUR_ANTHROPIC_API_KEY>", "test-pty-key");
        fs::write(self.config_home.join("sudocode.json"), sample)
            .expect("sudocode.json should be written");
    }
}

impl Drop for HarnessWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Read a file with retries — handles the race where a child process has
/// exited but the OS file cache hasn't flushed yet (common on CI VMs).
/// Returns `None` if the file still doesn't exist after all retries.
#[must_use]
pub fn read_file_with_retry(
    path: &std::path::Path,
    retries: u32,
    interval: Duration,
) -> Option<String> {
    for _ in 0..retries {
        if let Ok(content) = fs::read_to_string(path) {
            if !content.trim().is_empty() {
                return Some(content);
            }
        }
        std::thread::sleep(interval);
    }
    fs::read_to_string(path)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Whether the terminal repeats what the test sends in its output, as it shows
/// a person their typing, or carries it silently for a protocol.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalInput {
    Echoed,
    Silent,
}

/// Apply one isolation and terminal contract to both built and installed executables.
#[allow(
    clippy::too_many_arguments,
    reason = "One private launch path keeps every caller's isolation identical."
)]
fn spawn_binary_with_workspace(
    workspace: &HarnessWorkspace,
    config_home_override: Option<&std::path::Path>,
    bin: &std::path::Path,
    args: &[&str],
    timeout: Duration,
    env_vars: &[(&str, &str)],
    initial_size: Option<(u16, u16)>,
    input: TerminalInput,
) -> PtySession {
    let bin_str = bin.to_string_lossy().to_string();
    #[cfg(not(windows))]
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let home_str = workspace.home.display().to_string();

    // Determine the config home to use.
    let effective_config_home = config_home_override.map_or_else(
        || workspace.config_home.display().to_string(),
        |p| p.display().to_string(),
    );

    // Build a shell command that cd's into the workspace root before
    // exec'ing scode.  This is necessary because `PtySession::spawn`
    // inherits the test runner's CWD, but tool calls (read_file, grep,
    // bash) need to operate in the workspace where fixture files live.
    let workspace_root = workspace.root.display().to_string();

    // Use /usr/bin/env (full POSIX path) rather than bare `env` so we
    // do NOT rely on sh's PATH lookup. On Windows sh (Git Bash),
    // sh receives PATH in Windows format (semi-colon separated with
    // C:\ paths) and can't find `env` — the resulting `exec: env: not
    // found` masquerades as a 127 exit. `/usr/bin/env` resolves the
    // same way on Linux, macOS, and Git Bash on Windows.
    let mut cmd = exec_env_prefix(&workspace_root);
    write!(
        cmd,
        " SUDO_CODE_CONFIG_HOME={}",
        shell_quote(&effective_config_home)
    )
    .unwrap();
    write!(cmd, " HOME={}", shell_quote(&home_str)).unwrap();
    cmd.push_str(" NO_COLOR=1");
    // Git Bash already translated its inherited PATH for MSYS. Replacing it
    // with the native Windows string here makes MSYS parse drive-letter colons
    // as separators when launching scode, corrupting paths and hiding sh.exe.
    #[cfg(not(windows))]
    write!(cmd, " PATH={}", shell_quote(&path)).unwrap();
    // ConPTY starts with the Windows system environment, which may contain
    // Git's cmd/ but not its POSIX tools. Supply the shell's own tool directory
    // in MSYS spelling; MSYS converts it once when launching the native scode.
    #[cfg(windows)]
    cmd.push_str(" PATH=\"/usr/bin:$PATH\"");
    cmd.push_str(" TERM=xterm");
    // Provide a git identity via the environment (which git honors directly,
    // regardless of HOME/.gitconfig resolution). Without it, tests that drive
    // `git commit` (e.g. pty_bash_execution::git_init_write_commit_verify) hit
    // "git has no author identity configured" — the isolated HOME carries no
    // global gitconfig, and on Windows git does not resolve it to the workspace
    // HOME. GIT_*_NAME/EMAIL are inherited by the model's bash subprocess.
    write!(cmd, " GIT_AUTHOR_NAME={}", shell_quote("Scode Test")).unwrap();
    write!(
        cmd,
        " GIT_AUTHOR_EMAIL={}",
        shell_quote("scode-test@example.com")
    )
    .unwrap();
    write!(cmd, " GIT_COMMITTER_NAME={}", shell_quote("Scode Test")).unwrap();
    write!(
        cmd,
        " GIT_COMMITTER_EMAIL={}",
        shell_quote("scode-test@example.com")
    )
    .unwrap();
    // Scripted text pastes must not attach an image from the host clipboard.
    // The documented clipboard source treats a missing image as empty. Image
    // paste journeys override this default in `env_vars` below.
    let no_image = workspace.root.join("no-clipboard-image");
    write!(
        cmd,
        " SUDOCODE_CLIPBOARD_IMAGE={}",
        shell_quote(&no_image.display().to_string())
    )
    .unwrap();
    for (k, v) in env_vars {
        write!(cmd, " {}={}", k, shell_quote(v)).unwrap();
    }
    write!(cmd, " {}", shell_quote(&bin_str)).unwrap();
    for arg in args {
        write!(cmd, " {}", shell_quote(arg)).unwrap();
    }

    // The shell changes its own terminal before it becomes the child. ConPTY
    // has no such mode to change; the console there keeps its own behaviour.
    #[cfg(not(windows))]
    if input == TerminalInput::Silent {
        cmd.insert_str(0, "stty -echo && ");
    }
    #[cfg(windows)]
    let _ = input;

    let sh = resolve_sh();
    let mut sess = match initial_size {
        Some((rows, columns)) => PtySession::spawn_with_size(&sh, &["-c", &cmd], rows, columns),
        None => PtySession::spawn(&sh, &["-c", &cmd]),
    }
    .expect("spawn scode");
    sess.set_default_timeout(at_least(timeout));
    sess
}

/// Copy the credential files a live run needs out of the developer's real
/// config home and into the test's own, so the spawned `scode` reads a throwaway
/// copy.
///
/// Live mode used to point `SUDO_CODE_CONFIG_HOME` straight at
/// `~/.nexus/sudocode`, which meant every test that writes config — `/config
/// set`, `scode config`, auth-profile edits, cron registration — wrote to the
/// developer's real one. That is destructive rather than merely untidy: a run
/// of the full suite overwrote a real `sudocode.json` with the placeholder
/// `SAMPLE_SUDOCODE_JSON`, and every later live test then failed 401 against a
/// `<YOUR_..._API_KEY>` credential. Copying makes a live run as disposable as a
/// mock one while still using real credentials.
///
/// Only the three files that carry credentials or the model/account selection
/// are copied. Deliberately not the rest of the directory: `scode.exe` and its
/// backups are tens of megabytes each, and `crons.json` / `plugins/` are
/// exactly the developer state a hermetic run should start without.
pub fn copy_live_credentials(
    real_config_home: &std::path::Path,
    test_config_home: &std::path::Path,
) {
    for relative in ["sudocode.json", "settings.json"] {
        let source = real_config_home.join(relative);
        if source.exists() {
            fs::copy(&source, test_config_home.join(relative))
                .unwrap_or_else(|e| panic!("live {relative} should copy: {e}"));
        }
    }
    // Which account a live run bills is chosen per run, and only ever written
    // into this copy. `SCODE_LIVE_AUTH_PROFILE` names an account from
    // `auth_modes.proxy`; without it the run uses whatever the machine's config
    // already selects.
    //
    // This is deliberately not a change to the developer's global config. That
    // file is shared by every session on the machine, and editing it to pick an
    // account both fights whoever else is using it and pushes the choice onto
    // repositories that did not ask for it — one proxy account does not serve
    // every model, so a global repoint breaks unrelated work. Since
    // `auth_profile` now applies to registered models too (sudocode #556), a
    // per-run selection is enough.
    if let Ok(profile) = std::env::var("SCODE_LIVE_AUTH_PROFILE") {
        let profile = profile.trim();
        if !profile.is_empty() {
            let settings_path = test_config_home.join("settings.json");
            let mut settings: serde_json::Value = fs::read_to_string(&settings_path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            if let Some(object) = settings.as_object_mut() {
                object.insert(
                    "auth_profile".to_string(),
                    serde_json::Value::String(profile.to_string()),
                );
            }
            fs::write(
                &settings_path,
                serde_json::to_string_pretty(&settings).expect("settings.json should serialize"),
            )
            .expect("live settings.json should be written");
        }
    }

    // Cached model capabilities are not credentials, but copying them keeps a
    // live run from re-fetching the catalogue once per test.
    let capabilities = real_config_home
        .join("cache")
        .join("model-capabilities.json");
    if capabilities.exists() {
        let cache_dir = test_config_home.join("cache");
        fs::create_dir_all(&cache_dir).expect("live cache dir should be created");
        fs::copy(&capabilities, cache_dir.join("model-capabilities.json"))
            .expect("live model-capabilities.json should copy");
    }
}

/// `true` if `screen` shows the model being unreachable *for this account or
/// right now*, rather than the model genuinely misbehaving.
///
/// Live tests that name a specific model are only meaningful when the tester's
/// account can actually reach it. Proxy accounts are scoped to a subset of
/// models — a token with Claude access and nothing else answers
/// "This token has no access to model …" — and any account can hit a transient
/// rate limit or upstream outage. Neither says anything about the code under
/// test, so callers skip on this rather than fail, and stay account-agnostic.
///
/// Matches with all whitespace removed from both sides, because the screen is
/// a wrapped 80-column terminal: `no access to model o3-mini` can arrive split
/// across a line break, and a plain `contains` then misses it.
#[must_use]
pub fn model_unavailable_in_screen(screen: &str) -> bool {
    const MARKERS: &[&str] = &[
        // Account scope — the model exists, this token just can't use it.
        "no access to model",
        "model_not_found",
        "not supported",
        // Match the HTTP status label. Bare digits also occur in request IDs
        // and invalid parameter values, and must not turn real failures into skips.
        "api returned 404",
        // Transient capacity / connectivity.
        "api returned 429",
        "rate limit",
        "Rate limit",
        "overloaded",
        "saturated",
        "upstream",
        "api returned 503",
        "api returned 502",
        "timed out",
        "timeout",
        "ETIMEDOUT",
        "ECONNREFUSED",
        "connection refused",
        // Deliberately NOT here: `scode`'s own "still waiting on <host>" notice.
        // It is emitted once a turn passes `WAIT_NOTICE_FIRST` and then on an
        // interval, so every slow-but-successful live turn prints it. Treating
        // it as unavailability turns any assertion that outlasts its budget into
        // a skip — including a genuine miss, which a mutation test caught doing
        // exactly that. Slowness is answered by a bigger budget, not by a skip.
        // The proxy gateway has no channel for this model in the routing group
        // the request landed in. Arrives as a 500 rather than a 404, and repeats
        // on every retry until the routing config changes, so it is a statement
        // about the account's routing and not about the code under test.
        "可用渠道不存在",
    ];
    let squeezed: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    MARKERS.iter().any(|marker| {
        let marker: String = marker.chars().filter(|c| !c.is_whitespace()).collect();
        squeezed.contains(&marker)
    })
}

#[path = "../../rusty-sudocode-cli/tests/common/python.rs"]
mod python;
#[path = "../../rusty-sudocode-cli/tests/common/shell.rs"]
mod shell;

// `common` is compiled into every PTY test binary, so a helper only one suite
// needs is "unused" in all the others.
#[allow(unused_imports)]
pub use python::resolve_python;
pub use shell::resolve_sh;

/// Spawn an explicit binary with the supplied directory and environment.
pub fn spawn_binary_in_dir_with_env(
    binary: &std::path::Path,
    dir: &std::path::Path,
    args: &[&str],
    timeout: Duration,
    env: &[(&str, &std::path::Path)],
) -> Result<PtySession> {
    let bin_str = binary.to_string_lossy().to_string();
    let dir_str = dir.display().to_string();

    // Run `sh -c "cd <dir> && exec /usr/bin/env <scode> <args>"` on ALL
    // platforms. On Windows this uses Git Bash's `sh.exe` (via `resolve_sh`) —
    // the same mechanism `spawn_with_workspace` already relies on.
    //
    // The previous `#[cfg(windows)]` branch spawned `cmd /c "cd /d \"dir\" &&
    // \"scode\" ..."`, which portable_pty passes to `CreateProcessW` with
    // MSVC-style quoting — embedded quotes become `\"`. `cmd.exe` does NOT
    // understand backslash-escaped quotes, so it saw `cd /d \"dir\"` as an
    // invalid path, printed "the filename, directory name, or volume label
    // syntax is incorrect", and exited 1 WITHOUT ever launching scode. Tests
    // then saw a non-zero exit (and a false "4" match on the `ESC[?1004h`
    // terminal escape). Routing through `sh -c` + `/usr/bin/env` quotes
    // reliably and resolves the scode path identically on Linux, macOS, and
    // Git Bash (see the note in `spawn_with_workspace`).
    let mut cmd = exec_env_prefix(&dir_str);
    for (key, value) in env {
        write!(
            cmd,
            " {}={}",
            key,
            shell_quote(&value.display().to_string())
        )
        .unwrap();
    }
    write!(cmd, " {}", shell_quote(&bin_str)).unwrap();
    for arg in args {
        write!(cmd, " {}", shell_quote(arg)).unwrap();
    }
    let sh = resolve_sh();
    let mut sess = PtySession::spawn(&sh, &["-c", &cmd])?;
    sess.set_default_timeout(at_least(timeout));
    Ok(sess)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_millis();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Instruction discovery walks physical ancestors, independently of HOME.
    // Windows' default temp directory is inside the real user profile, so an
    // editor test could otherwise open and overwrite the user's AGENTS.md.
    let requested = std::env::var_os("SCODE_TEST_TEMP_DIR").map(PathBuf::from);
    let candidates = std::iter::once(requested.clone().unwrap_or_else(std::env::temp_dir));
    #[cfg(windows)]
    let candidates = candidates.chain(
        requested
            .is_none()
            .then(|| std::env::var_os("PUBLIC"))
            .flatten()
            .map(|public| PathBuf::from(public).join("scode-pty")),
    );
    let mut candidates = candidates;
    let base = candidates.find(|base| {
        base.is_absolute() && base.ancestors().all(|ancestor| {
            !ancestor.join("AGENTS.md").exists()
                && !ancestor.join(".nexus/sudocode/AGENTS.md").exists()
        })
    }).expect("PTY workspace would inherit external AGENTS.md; set SCODE_TEST_TEMP_DIR to an instruction-free directory");
    base.join(format!(
        "scode-pty-{label}-{}-{millis}-{counter}",
        std::process::id()
    ))
}

#[allow(dead_code)]
#[path = "../../rusty-sudocode-cli/tests/common/render_measurement.rs"]
pub mod render_measurement;
#[path = "../../rusty-sudocode-cli/tests/common/terminal_host.rs"]
pub mod terminal_host;
