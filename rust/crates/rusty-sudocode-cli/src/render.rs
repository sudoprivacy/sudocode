use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::style::{Color, ContentStyle};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

pub(crate) mod activity;
pub(crate) mod code_preview;
mod code_theme;
mod color_math;
mod color_theme;
pub(crate) mod diff_colors;
pub(crate) mod grapheme_probe;
mod hyperlink;
pub(crate) mod layout_policy;
pub(crate) mod left_frame;
mod mermaid;
pub(crate) mod output;
pub(crate) mod spinner_progress;
pub(crate) mod startup;
use spinner_progress::SpinnerProgress;
pub(crate) mod terminal_palette;
pub use color_theme::{theme, ColorTheme, TextRole};

mod styled_line;
pub(crate) mod styled_text;
mod table;
pub(crate) mod text_layout;
pub(crate) mod wake;
mod word_wrap;

pub(crate) use styled_line::StyledLine;
use styled_text::StyledText;
use text_layout::display_width as visible_width;

/// Terminal color capability tier, detected from environment variables.
///
/// `syntect` emits 24-bit truecolor escapes unconditionally; on terminals that
/// only advertise 256-color or 16-color these can render as garbage or as the
/// wrong colors. Detect once at renderer construction and route the highlight
/// path accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSupport {
    /// No ANSI color (`NO_COLOR` set, `TERM=dumb`, or `TERM` unset).
    NoColor,
    /// 4-bit ANSI (8 named colors + 8 bright).
    Ansi16,
    /// 8-bit (256-color palette).
    Ansi256,
    /// 24-bit RGB.
    TrueColor,
}

impl ColorSupport {
    /// Detect the color tier from the process environment.
    ///
    /// Detection precedence:
    /// 1. `NO_COLOR` set to any non-empty value → `NoColor` (<https://no-color.org>).
    /// 2. `TERM=dumb` → `NoColor` (an explicit "no capabilities" declaration).
    /// 3. `COLORTERM=truecolor` / `24bit`, or `TERM` ending in `-direct` → `TrueColor`.
    /// 4. `TERM` ending in `-256color` → `Ansi256`.
    /// 5. `TERM` unset: Windows consoles do not set it — it is a POSIX
    ///    convention, not a capability signal — so the console's own VT state
    ///    decides: virtual-terminal processing enabled → `TrueColor` (Windows
    ///    Terminal and ConPTY render 24-bit), otherwise `Ansi256`. On every
    ///    other platform an unset `TERM` really does mean "no terminal here"
    ///    → `NoColor`.
    /// 6. Default → `Ansi256` (assumed by virtually every modern emulator even
    ///    when `TERM=xterm` lacks the suffix; emitting 256-color escapes on a
    ///    16-color terminal degrades gracefully whereas truecolor does not).
    ///
    /// Treating an unset `TERM` as "no color" is what made every Windows
    /// session render white: the variable is absent by design there, so the
    /// check fired before `COLORTERM` — which the same terminals *do* set —
    /// could ever be read.
    #[must_use]
    pub fn detect() -> Self {
        static SUPPORT: std::sync::OnceLock<ColorSupport> = std::sync::OnceLock::new();
        *SUPPORT.get_or_init(|| {
            Self::detect_from_env(
                |key| std::env::var(key).ok(),
                crate::windows_console::vt_processing_enabled(),
            )
        })
    }

    /// `vt_enabled` is the host console's virtual-terminal state, injected so
    /// this stays a pure function and the Windows branch is testable from any
    /// platform.
    fn detect_from_env(get: impl Fn(&str) -> Option<String>, vt_enabled: bool) -> Self {
        if get("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return Self::NoColor;
        }
        let term = get("TERM").unwrap_or_default();
        if term == "dumb" {
            return Self::NoColor;
        }
        let colorterm = get("COLORTERM").unwrap_or_default();
        if matches!(colorterm.as_str(), "truecolor" | "24bit") || term.ends_with("-direct") {
            return Self::TrueColor;
        }
        if term.is_empty() {
            return if cfg!(windows) {
                if vt_enabled {
                    Self::TrueColor
                } else {
                    Self::Ansi256
                }
            } else {
                Self::NoColor
            };
        }
        if term.ends_with("-256color") {
            return Self::Ansi256;
        }
        Self::Ansi256
    }
}

/// Match the perceptually closest fixed xterm color, as Codex does.
fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    match color_math::foreground((r, g, b), None, ColorSupport::Ansi256) {
        Color::AnsiValue(index) => index,
        _ => unreachable!("a complete fixed palette always has a nearest color"),
    }
}

impl ColorSupport {
    fn color(self, color: Color) -> Color {
        match (self, color) {
            (Self::NoColor, _) => Color::Reset,
            (Self::Ansi16, Color::Rgb { .. }) => Color::Reset,
            (Self::Ansi256, Color::Rgb { r, g, b }) => Color::AnsiValue(rgb_to_ansi256(r, g, b)),
            (_, color) => color,
        }
    }
}

/// Convert a `Color` to its ANSI foreground escape sequence.
#[inline]
pub fn ansi_fg(color: Color) -> String {
    match color {
        Color::Black => "\x1b[30m".to_string(),
        Color::DarkRed => "\x1b[31m".to_string(),
        Color::DarkGreen => "\x1b[32m".to_string(),
        Color::DarkYellow => "\x1b[33m".to_string(),
        Color::DarkBlue => "\x1b[34m".to_string(),
        Color::DarkMagenta => "\x1b[35m".to_string(),
        Color::DarkCyan => "\x1b[36m".to_string(),
        Color::Grey => "\x1b[37m".to_string(),
        Color::DarkGrey => "\x1b[90m".to_string(),
        Color::Red => "\x1b[91m".to_string(),
        Color::Green => "\x1b[92m".to_string(),
        Color::Yellow => "\x1b[93m".to_string(),
        Color::Blue => "\x1b[94m".to_string(),
        Color::Magenta => "\x1b[95m".to_string(),
        Color::Cyan => "\x1b[96m".to_string(),
        Color::White => "\x1b[97m".to_string(),
        Color::AnsiValue(n) => format!("\x1b[38;5;{n}m"),
        Color::Rgb { r, g, b } => format!("\x1b[38;2;{r};{g};{b}m"),
        Color::Reset => String::new(),
    }
}

/// ANSI bold + fg.
#[inline]
pub fn ansi_bold_fg(color: Color) -> String {
    format!("\x1b[1m{}", ansi_fg(color))
}

/// ANSI reset.
pub const RESET: &str = "\x1b[0m";
/// ANSI dim.
pub const DIM: &str = "\x1b[2m";
/// ANSI bold.
pub const BOLD: &str = "\x1b[1m";

/// For unit tests that assert colors for an explicit `ColorSupport`. crossterm
/// also leaves colors out whenever `NO_COLOR` is set, as it is for the
/// commands a scode session runs, so force them on. iocraft draws with its own
/// crossterm, which this cannot reach.
#[cfg(test)]
pub(crate) fn force_test_colors() {
    crossterm::style::Colored::set_ansi_color_disabled(false);
}

/// The REPL prompt glyph (`❯`) and the space after it — the exact prefix a
/// prompt line starts with. Single source of truth: the live input line, the
/// resumed-history echo, and any other prompt reprint all reference this so
/// they can never drift (a past bug rendered resumed messages with `›` while
/// the live prompt used `❯`).
pub const PROMPT_PREFIX: &str = "\u{276f} ";

/// Width of the left gutter. Columns 0–1 hold only markers: the prompt glyph
/// ([`PROMPT_PREFIX`]), prose leads (`•`, `✻`), `↳` for queued input, choice
/// markers and frame borders. Every row's text starts at this column — prose,
/// the status line, todo panel, question heading and footer alike — so the
/// left edge of text is one straight line. The brand spinner's four-cell mark
/// is the one marker wider than the gutter.
pub const GUTTER_COLS: usize = 2;
/// [`GUTTER_COLS`] spaces: the gutter of a row without a marker.
pub const GUTTER: &str = "  ";

/// Shared spinner reference for streaming and tool execution layers.
/// Clone is cheap — `ProgressBar` is internally `Arc`-wrapped.
#[derive(Clone)]
pub struct SpinnerRef {
    progress: Arc<SpinnerProgress>,
    is_thinking: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
    draw_lock: Arc<Mutex<()>>,
    activity: Option<activity::ActivityState>,
}

impl SpinnerRef {
    /// Create a `SpinnerRef` from the foreground activity projection. Convenience wrapper
    /// for the iocraft REPL path, sharing the same activity clock.
    pub fn from_activity_state(state: &activity::ActivityState) -> Self {
        Self {
            progress: Arc::clone(state.progress()),
            is_thinking: Arc::new(AtomicBool::new(false)),
            is_paused: Arc::new(AtomicBool::new(false)),
            draw_lock: Arc::new(Mutex::new(())),
            activity: Some(state.clone()),
        }
    }

    /// Pause the spinner, run the closure, resume the spinner.
    pub fn suspend<F: FnOnce() -> R, R>(&self, f: F) -> R {
        self.pause();
        let result = f();
        self.resume();
        result
    }

    /// Suspend only the legacy spinner while writing to its terminal row.
    /// Inline output has its own region; foreground activity remains visible.
    pub fn pause(&self) {
        self.is_paused.store(true, Ordering::SeqCst);
        if self.activity.is_some() {
            return;
        }
        // A frame may already be drawing when the flag changes. Wait for
        // that draw to finish before clearing; a timed sleep cannot fence a
        // descheduled updater and lets its frame land in durable output.
        let _draw = self.draw_lock.lock().unwrap();
        let mut stdout = io::stdout().lock();
        let _ = write!(stdout, "\r\x1b[2K").and_then(|()| stdout.flush());
    }

    /// Resume the spinner after a pause.
    pub fn resume(&self) {
        self.progress.record_activity();
        self.is_paused.store(false, Ordering::SeqCst);
    }

    pub fn set_thinking(&self, on: bool) {
        self.progress.record_activity();
        if let Some(activity) = &self.activity {
            activity.set_reasoning(on);
        }
        self.is_thinking.store(on, Ordering::SeqCst);
    }

    pub fn set_retry(&self, attempt: u32, max_retries: u32, reason: &str) {
        if let Some(activity) = &self.activity {
            activity.set_retry(attempt, max_retries, reason);
        }
    }

    pub fn add_response_bytes(&self, n: u32) {
        self.progress.add_response_bytes(n);
    }
}

/// Owns the spinner lifecycle. Created in `run_turn()`, shared via `SpinnerRef`.
pub struct SpinnerHandle {
    pb: ProgressBar,
    progress: Arc<SpinnerProgress>,
    is_thinking: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
    draw_lock: Arc<Mutex<()>>,
    token_budget: Option<u32>,
    label: String,
    model: Option<String>,
    start_time: Instant,
    stop: Arc<AtomicBool>,
    updater: Option<std::thread::JoinHandle<()>>,
}

impl SpinnerHandle {
    #[must_use]
    pub fn new(label: &str, model: Option<&str>, token_budget: Option<u32>) -> Self {
        let pb = ProgressBar::with_draw_target(None, ProgressDrawTarget::stdout());
        pb.set_style(ProgressStyle::with_template("{msg}").unwrap());

        let progress = Arc::new(SpinnerProgress::new());
        let is_thinking = Arc::new(AtomicBool::new(false));
        let is_paused = Arc::new(AtomicBool::new(false));
        let draw_lock = Arc::new(Mutex::new(()));
        let stop = Arc::new(AtomicBool::new(false));

        let mut handle = Self {
            pb,
            progress,
            is_thinking,
            is_paused,
            draw_lock,
            token_budget,
            label: label.to_string(),
            model: model.map(ToString::to_string),
            start_time: Instant::now(),
            stop,
            updater: None,
        };
        handle.start_updater();
        handle
    }

    /// Get a cheap, cloneable reference for the streaming / tool layers.
    #[must_use]
    pub fn spinner_ref(&self) -> SpinnerRef {
        SpinnerRef {
            progress: Arc::clone(&self.progress),
            is_thinking: Arc::clone(&self.is_thinking),
            is_paused: Arc::clone(&self.is_paused),
            draw_lock: Arc::clone(&self.draw_lock),
            activity: None,
        }
    }

    fn start_updater(&mut self) {
        let pb = self.pb.clone();
        let stop = Arc::clone(&self.stop);
        let progress = Arc::clone(&self.progress);
        let is_thinking = Arc::clone(&self.is_thinking);
        let is_paused = Arc::clone(&self.is_paused);
        let draw_lock = Arc::clone(&self.draw_lock);
        let label = self.label.clone();
        let model = self.model.clone();
        let start_time = self.start_time;
        let token_budget = self.token_budget;

        self.updater = Some(std::thread::spawn(move || {
            let mut frame_index: usize = 0;
            while !stop.load(Ordering::SeqCst) {
                let draw = draw_lock.lock().unwrap();
                let paused = is_paused.load(Ordering::SeqCst);
                if !paused {
                    let thinking = is_thinking.load(Ordering::SeqCst);
                    let current_label = if thinking {
                        activity::THINKING_LABEL
                    } else {
                        &label
                    };
                    let line = activity::progress_line(
                        frame_index,
                        current_label,
                        activity::ProgressValues {
                            model: model.as_deref(),
                            elapsed: start_time.elapsed().as_secs_f64(),
                            bytes: progress.response_bytes(),
                            token_budget,
                        },
                        query_terminal_width(),
                        progress.is_stalled(thinking),
                    );
                    frame_index += 1;
                    pb.set_message(line);
                    pb.tick();
                }
                drop(draw);
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        }));
    }

    fn stop_updater(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.updater.take() {
            let _ = handle.join();
        }
    }

    /// Stop the spinner and clear its line without printing a final message.
    pub fn clear(&mut self) {
        self.stop_updater();
        self.pb.finish_and_clear();
    }

    pub fn fail(&mut self, label: &str) {
        self.stop_updater();
        self.pb.finish_and_clear();
        let error = theme().fg_seq(TextRole::Error);
        println!("{error}✘ {label}{RESET}");
    }
}

#[cfg(test)]
mod spinner_tests {
    use super::parse_token_budget;

    #[test]
    fn parses_shorthand_budget() {
        assert_eq!(parse_token_budget("+500k do something"), Some(500_000));
        assert_eq!(parse_token_budget("do something +2m"), Some(2_000_000));
        assert_eq!(parse_token_budget("+1.5k"), Some(1_500));
        assert_eq!(parse_token_budget("+1b"), Some(1_000_000_000));
    }

    #[test]
    fn returns_none_without_budget() {
        assert_eq!(parse_token_budget("Write an essay"), None);
        assert_eq!(parse_token_budget(""), None);
        assert_eq!(parse_token_budget("500k"), None); // no + prefix
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(parse_token_budget("+500K"), Some(500_000));
        assert_eq!(parse_token_budget("+2M"), Some(2_000_000));
    }
}

/// Parse a token budget from user input. Matches CC's shorthand:
/// - Start/end anchored: `+500k`, `+2m`, `+1.5k`
/// - Case insensitive suffixes: k=1000, m=1M, b=1B
///
/// Returns `None` if no budget found.
pub fn parse_token_budget(text: &str) -> Option<u32> {
    // Scan for `+<number><suffix>` tokens anywhere in the text.
    for token in text.split_whitespace() {
        if let Some(result) = parse_budget_token(token.trim_end_matches(|c| ".!?".contains(c))) {
            return Some(result);
        }
    }
    None
}

fn parse_budget_token(token: &str) -> Option<u32> {
    let mut token = token.strip_prefix('+')?.chars();
    let multiplier = match token.next_back()?.to_ascii_lowercase() {
        'k' => 1_000.0,
        'm' => 1_000_000.0,
        'b' => 1_000_000_000.0,
        _ => return None,
    };
    let value: f64 = token.as_str().parse().ok()?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Budget literals truncate fractional tokens and saturate at u32 bounds."
    )]
    let result = (value * multiplier) as u32;
    (result > 0).then_some(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ListKind {
    Unordered,
    Ordered { next_index: u64 },
}

#[derive(Debug, Default, Clone, PartialEq)]
struct TableState {
    alignments: Vec<pulldown_cmark::Alignment>,
    headers: Vec<StyledText>,
    rows: Vec<Vec<StyledText>>,
    current_row: Vec<StyledText>,
    current_cell: StyledText,
    in_head: bool,
}

impl TableState {
    fn push_cell(&mut self) {
        self.current_cell.trim();
        self.current_row
            .push(std::mem::take(&mut self.current_cell));
    }

    fn finish_row(&mut self) {
        if self.current_row.is_empty() {
            return;
        }
        let row = std::mem::take(&mut self.current_row);
        if self.in_head {
            self.headers = row;
        } else {
            self.rows.push(row);
        }
    }
}

/// Columns a top-level list is set in from the paragraph edge. At 0 the
/// bullet sat flush with the surrounding prose and the narrow `•` glyph
/// made the left edge look ragged; two columns hangs the list inside the
/// paragraph the way GitHub / CC render it.
const TOP_LEVEL_LIST_INDENT: usize = 2;

#[derive(Debug, Default, Clone, PartialEq)]
struct RenderState {
    code_block_complete: bool,
    base_style: ContentStyle,
    inline_styles: Vec<ContentStyle>,
    quote: usize,
    list_stack: Vec<ListKind>,
    /// Column where markers of the list at each `list_stack` level start.
    /// Top-level lists start at 2; a nested list starts at its parent item's
    /// content column, so its markers align under the parent's text
    /// regardless of the parent marker's width ("• " = 2, "10. " = 4).
    list_indents: Vec<usize>,
    /// Column where the current item's content starts (marker column plus
    /// marker width). Continuation lines inside the item (soft/hard breaks)
    /// indent to this column so they align under the first line's text.
    item_content_col: usize,
    parent_item_cols: Vec<usize>,
    max_width: usize,
    /// Set by the driver loop at `Start(Tag::List)`: true when the source has
    /// no blank line between the previous block and this top-level list.
    bind_top_level_list: bool,
    link_stack: Vec<LinkState>,
    table: Option<TableState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkState {
    destination: String,
    text: StyledText,
}

impl RenderState {
    /// Close the current prose line while its structure is known: wrap it
    /// between words, hanging continuation rows under the text — a list
    /// item's content column, a quote's text, or the paragraph's edge (the
    /// response gutter is added later). Code never reaches here, and anything
    /// still too wide is hard-wrapped by the response layout.
    fn wrap_prose_line(&self, output: &mut StyledText) {
        if output.text.ends_with('\n') {
            return;
        }
        let start = output.text.rfind('\n').map_or(0, |pos| pos + 1);
        if text_layout::display_width(&output.text[start..]) <= self.max_width {
            return;
        }
        let indent = if self.list_stack.is_empty() {
            2 * self.quote
        } else {
            self.item_content_col
        };
        let rows = text_layout::wrap_words_with_indent(
            output,
            start..output.text.len(),
            self.max_width,
            0,
            indent,
        );
        output.truncate(start);
        for (index, (row, _)) in rows.iter().enumerate() {
            if index > 0 {
                output.plain("\n");
            }
            output.append(row);
        }
    }

    #[inline]
    fn text_style(&self) -> ContentStyle {
        self.inline_styles
            .last()
            .copied()
            .unwrap_or(self.base_style)
    }

    fn push_style(&mut self, theme: ColorTheme, support: ColorSupport, role: TextRole) {
        self.inline_styles
            .push(theme.overlay(self.text_style(), role, support));
    }

    fn destination<'a>(&'a mut self, output: &'a mut StyledText) -> &'a mut StyledText {
        if let Some(link) = self.link_stack.last_mut() {
            &mut link.text
        } else if let Some(table) = self.table.as_mut() {
            &mut table.current_cell
        } else {
            output
        }
    }

    fn append_text(&mut self, output: &mut StyledText, text: &str) {
        self.append_style(output, text, self.text_style());
    }

    fn append_style(&mut self, output: &mut StyledText, text: &str, style: ContentStyle) {
        let target = self.destination(output);
        if StyledText::needs_decoding(text) {
            target.append(&StyledText::from_ansi_with_style(text, style));
        } else {
            target.push(style, text);
        }
    }
}

#[derive(Debug)]
pub struct TerminalRenderer {
    color_theme: ColorTheme,
    color_support: ColorSupport,
    link_display: hyperlink::LinkDisplay,
}

impl Default for TerminalRenderer {
    fn default() -> Self {
        Self {
            color_theme: *theme(),
            color_support: ColorSupport::detect(),
            link_display: hyperlink::LinkDisplay::detect(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkdownView {
    Complete,
    LiveProse,
}

impl TerminalRenderer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn color_support(&self) -> ColorSupport {
        self.color_support
    }

    #[cfg(test)]
    pub(crate) fn with_color_support(mut self, support: ColorSupport) -> Self {
        self.color_support = support;
        self
    }

    /// Adapt prompt content through the same Markdown engine as answers,
    /// transcript replay and peer messages. Keep styles structured for UI reuse.
    #[must_use]
    pub(crate) fn render_prompt_text(
        &self,
        content: &runtime::PromptText,
        width: usize,
    ) -> styled_text::StyledText {
        match content {
            runtime::PromptText::Plain(text) => styled_text::StyledText::from_ansi(text),
            runtime::PromptText::Markdown(text) => {
                let mut rendered = self.render_markdown_styled_with_width(text, width);
                rendered.truncate(rendered.text.trim_end_matches('\n').len());
                rendered
            }
        }
    }

    /// Both REPLs and the document inspector present the exact saved source.
    /// Plan framing reuses the normal Markdown engine and transcript frame.
    #[must_use]
    pub(crate) fn render_question_document(
        &self,
        content: &runtime::PromptText,
        presentation: &runtime::QuestionPresentation,
        width: usize,
    ) -> String {
        match presentation {
            runtime::QuestionPresentation::Question => {
                let rendered = self.render_prompt_text(content, width);
                let mut text = String::new();
                rendered.write_ansi_lines(&mut text);
                text
            }
            runtime::QuestionPresentation::PlanReview { plan_file, .. } => {
                self.render_plan_document(content, plan_file, "awaiting review", width)
            }
        }
    }

    /// A complete review document in history, shared by live review and resume.
    #[must_use]
    pub(crate) fn render_plan_document(
        &self,
        content: &runtime::PromptText,
        plan_file: &str,
        state: &str,
        width: usize,
    ) -> String {
        let rendered = self.render_prompt_text(content, left_frame::body_width(width));
        let mut text = String::new();
        rendered.write_ansi_lines(&mut text);
        let path = format!("File: {plan_file}");
        format!(
            "\n{}\n",
            left_frame::render(
                &format!("Plan · {state}"),
                left_frame::HeaderLayout::Clip,
                [path.as_str(), "", text.as_str()]
                    .into_iter()
                    .skip(if plan_file.is_empty() { 2 } else { 0 }),
                width,
                theme().color(TextRole::Brand),
                left_frame::Tail::Closed,
            )
        )
    }

    #[must_use]
    pub(crate) fn render_markdown_with_width(&self, markdown: &str, width: usize) -> String {
        let rendered = self.render_markdown_styled_with_width(markdown, width);
        let mut output = String::new();
        rendered.write_ansi_lines(&mut output);
        output
    }

    pub(crate) fn render_prose_preview(&self, markdown: &str, width: usize) -> Option<StyledText> {
        // A header row can arrive before its table separator.
        if markdown.trim().is_empty() || markdown.contains('|') {
            return None;
        }
        let rendered = self.render_markdown(markdown, width, MarkdownView::LiveProse);
        (!rendered.text.is_empty()).then_some(rendered)
    }

    pub(crate) fn render_markdown_styled_with_width(
        &self,
        markdown: &str,
        width: usize,
    ) -> StyledText {
        self.render_markdown(markdown, width, MarkdownView::Complete)
    }

    fn render_markdown(&self, markdown: &str, width: usize, view: MarkdownView) -> StyledText {
        let normalized = normalize_nested_fences(markdown);
        let normalized = markdown_source(&normalized);
        let mut output = StyledText::default();
        let mut state = RenderState {
            base_style: self
                .color_theme
                .style_for(TextRole::Body, self.color_support),
            max_width: width.max(1),
            ..RenderState::default()
        };
        let mut code_language = String::new();
        let mut code_buffer = String::new();
        let mut in_code_block = false;
        let mut code_range = 0..0;
        let mut code_content_end = 0;

        for (event, range) in Parser::new_ext(&normalized, Options::all()).into_offset_iter() {
            match &event {
                Event::Start(
                    Tag::CodeBlock(_) | Tag::Table(_) | Tag::HtmlBlock | Tag::MetadataBlock(_),
                )
                | Event::Html(_)
                    if view == MarkdownView::LiveProse =>
                {
                    // Fenced previews have their own highlighter. Compound blocks
                    // and raw markup wait for the complete source.
                    return StyledText::default();
                }
                Event::Start(Tag::CodeBlock(_)) => {
                    code_range = range.clone();
                    code_content_end = range.start;
                }
                Event::Text(_) if in_code_block => code_content_end = range.end,
                Event::End(TagEnd::CodeBlock) => {
                    state.code_block_complete = mermaid::has_closing_fence(
                        &normalized,
                        code_range.clone(),
                        code_content_end,
                    );
                }
                _ => {}
            }
            // Decide top-level list binding from the SOURCE, not from the
            // rendered output: pulldown-cmark emits identical events for
            // "Label\n- a" and "Label\n\n- a", but the byte offset lets us
            // look at what the author actually wrote. Keying on the source
            // keeps the behaviour identical across every caller — streamed
            // chunks, non-streaming blocks, and transcript replay — where an
            // output-based heuristic diverged between them.
            if let Event::Start(Tag::List(_)) = &event {
                state.bind_top_level_list = state.list_stack.is_empty()
                    && !Self::blank_line_precedes_impl(&normalized, range.start);
            }
            self.render_event(
                event,
                &mut state,
                &mut output,
                &mut code_buffer,
                &mut code_language,
                &mut in_code_block,
            );
        }

        if self.color_support == ColorSupport::NoColor {
            output.clear_styles();
        }
        output
    }

    /// Whether the source has a blank line immediately before byte offset
    /// `start` (the start of a block, as reported by pulldown-cmark's offset
    /// iterator). Walks back over the block's own leading indentation and any
    /// whitespace-only lines; two or more newlines mean the author separated
    /// the blocks with a blank line.
    fn blank_line_precedes_impl(source: &str, start: usize) -> bool {
        let bytes = source.as_bytes();
        let mut newlines = 0usize;
        for &byte in bytes[..start].iter().rev() {
            match byte {
                b'\n' => newlines += 1,
                // Trailing spaces/tabs on the prior line, indentation of this
                // one, and CRs of CRLF endings don't affect blankness.
                b' ' | b'\t' | b'\r' => {}
                _ => break,
            }
        }
        newlines >= 2
    }

    #[allow(clippy::too_many_lines)]
    fn render_event(
        &self,
        event: Event<'_>,
        state: &mut RenderState,
        output: &mut StyledText,
        code_buffer: &mut String,
        code_language: &mut String,
        in_code_block: &mut bool,
    ) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                state.inline_styles.push(self.color_theme.heading_style(
                    level,
                    self.color_support,
                    state.text_style(),
                ));
                Self::start_heading(output);
            }
            Event::End(TagEnd::Paragraph) => {
                if state.list_stack.is_empty() {
                    state.wrap_prose_line(output);
                    output.plain("\n\n");
                }
                // Inside a list, End(Item) handles the newline.
            }
            Event::Start(Tag::BlockQuote(..)) => self.start_quote(state, output),
            Event::End(TagEnd::BlockQuote(..)) => {
                state.quote = state.quote.saturating_sub(1);
                state.inline_styles.pop();
                output.plain("\n");
            }
            Event::End(TagEnd::Heading(..)) => {
                state.wrap_prose_line(output);
                state.inline_styles.pop();
                output.plain("\n\n");
            }
            Event::End(TagEnd::Item) => {
                // A nested list that just closed inside this item already
                // ends with its own newline; pushing another here opened a
                // blank hole between the nested items and the next sibling.
                if !output.text.ends_with('\n') {
                    state.wrap_prose_line(output);
                    state.append_text(output, "\n");
                }
                state.item_content_col = state.parent_item_cols.pop().unwrap_or(0);
            }
            Event::SoftBreak | Event::HardBreak => {
                state.wrap_prose_line(output);
                state.append_text(output, "\n");
                // Inside a list item, align the continuation line under the
                // item's text — without this it landed at column 0, hanging
                // left of the marker.
                if !state.list_stack.is_empty() && state.item_content_col > 0 {
                    state.append_text(output, &" ".repeat(state.item_content_col));
                }
            }
            Event::Start(Tag::List(first_item)) => {
                let indent = if state.list_stack.is_empty() {
                    // Bind a top-level list to the block that introduces it:
                    // `End(Paragraph)` emitted "\n\n", which put a blank line
                    // between a label and its own bullets even when the
                    // author wrote them adjacent. `bind_top_level_list` is
                    // decided from the source text by the driver loop, so an
                    // author-written blank line is never collapsed.
                    if state.bind_top_level_list && output.text.ends_with("\n\n") {
                        output.truncate(output.text.len() - 1);
                    }
                    TOP_LEVEL_LIST_INDENT
                } else {
                    // A nested list opens while its parent item's text is
                    // still on the current line, and only `End(Item)` emits a
                    // break — so without this the child items rendered inline
                    // after their parent ("• outer  • inner" on one row).
                    if !output.text.ends_with('\n') {
                        state.wrap_prose_line(output);
                        output.plain("\n");
                    }
                    // Nested markers start at the parent item's content
                    // column, aligning under its text whatever the parent
                    // marker's width.
                    state.item_content_col
                };
                let kind = match first_item {
                    Some(index) => ListKind::Ordered { next_index: index },
                    None => ListKind::Unordered,
                };
                state.list_stack.push(kind);
                state.list_indents.push(indent);
            }
            Event::End(TagEnd::List(..)) => {
                state.list_stack.pop();
                state.list_indents.pop();
                // Only a top-level list closes the block (its last item's
                // newline plus this one separate it from what follows). A
                // nested close leaves the newline to the enclosing
                // `End(Item)` — emitting one here as well stacked up into
                // blank lines in the middle of the outer list.
                if state.list_stack.is_empty() {
                    output.plain("\n");
                }
            }
            Event::Start(Tag::Item) => self.start_item(state, output),
            Event::Start(Tag::CodeBlock(kind)) => {
                *in_code_block = true;
                *code_language = match kind {
                    CodeBlockKind::Indented => String::from("text"),
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                };
                code_buffer.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                self.finish_code_block(code_buffer, code_language, state, output);
                *in_code_block = false;
                code_language.clear();
                code_buffer.clear();
            }
            Event::Start(Tag::Emphasis) => {
                state.push_style(self.color_theme, self.color_support, TextRole::Emphasis);
            }
            Event::Start(Tag::Strong) => {
                state.push_style(self.color_theme, self.color_support, TextRole::ProseStrong);
            }
            Event::Start(Tag::Strikethrough) => state.push_style(
                self.color_theme,
                self.color_support,
                TextRole::Strikethrough,
            ),
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                state.inline_styles.pop();
            }
            Event::Code(code) => {
                let style = self.color_theme.overlay(
                    state.text_style(),
                    TextRole::Code,
                    self.color_support,
                );
                state.append_style(output, &code, style);
            }
            Event::Rule => output.push(
                self.color_theme
                    .style_for(TextRole::Border, self.color_support),
                "---\n",
            ),
            Event::Text(text) => {
                self.push_text(text.as_ref(), state, output, code_buffer, *in_code_block);
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                state.append_text(output, &html);
            }
            Event::FootnoteReference(reference) => {
                state.append_text(output, &format!("[{reference}]"));
            }
            Event::TaskListMarker(done) => {
                state.append_text(output, if done { "[x] " } else { "[ ] " });
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                state.append_text(output, &math);
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                state.link_stack.push(LinkState {
                    destination: dest_url.to_string(),
                    text: StyledText::default(),
                });
            }
            Event::End(TagEnd::Link) => {
                if let Some(link) = state.link_stack.pop() {
                    let rendered = self.render_link(&link, state.text_style());
                    state.destination(output).append(&rendered);
                }
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                state.append_style(
                    output,
                    &format!("[image:{dest_url}]"),
                    self.color_theme
                        .style_for(TextRole::Accent, self.color_support),
                );
            }
            Event::Start(Tag::Table(alignments)) => {
                state.table = Some(TableState {
                    alignments,
                    ..TableState::default()
                });
            }
            Event::End(TagEnd::Table) => {
                if let Some(table) = state.table.take() {
                    output.append(&table::render(
                        &table.headers,
                        &table.rows,
                        &table.alignments,
                        state.max_width,
                        self.color_theme,
                        self.color_support,
                    ));
                    output.plain("\n\n");
                }
            }
            Event::Start(Tag::TableHead) => {
                if let Some(table) = state.table.as_mut() {
                    table.in_head = true;
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(table) = state.table.as_mut() {
                    table.finish_row();
                    table.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(table) = state.table.as_mut() {
                    table.current_row.clear();
                    table.current_cell.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(table) = state.table.as_mut() {
                    table.finish_row();
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(table) = state.table.as_mut() {
                    table.current_cell.clear();
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(table) = state.table.as_mut() {
                    table.push_cell();
                }
            }
            Event::Start(Tag::Paragraph | Tag::MetadataBlock(..) | _)
            | Event::End(TagEnd::Image | TagEnd::MetadataBlock(..) | _) => {}
        }
    }

    fn render_link(&self, link: &LinkState, base_style: ContentStyle) -> StyledText {
        let label = &link.text;
        let destination = &link.destination;
        let local = destination.starts_with('/')
            || destination.starts_with("~/")
            || destination.starts_with("./")
            || destination.starts_with("../")
            || destination.starts_with("file://")
            || destination.starts_with("\\\\")
            || matches!(destination.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
        let mut rendered = StyledText::default();
        if local {
            let style = self
                .color_theme
                .overlay(base_style, TextRole::Code, self.color_support);
            let name = label.text.trim();
            if !name.is_empty()
                && name != destination
                && !destination.ends_with(&format!("/{name}"))
            {
                rendered.append(label);
                rendered.push(base_style, " (");
                rendered.push(style, destination);
                rendered.push(base_style, ")");
            } else {
                rendered.push(style, destination);
            }
            return rendered;
        }
        let target = self
            .link_display
            .enabled()
            .then(|| hyperlink::destination(destination))
            .flatten();
        for (style, text) in label.spans(0..label.text.len()) {
            rendered.push_link(
                self.color_theme
                    .overlay(style, TextRole::Link, self.color_support),
                text,
                target.as_ref(),
            );
        }
        if label.text != *destination
            && (target.is_none() || self.link_display.show_destination() || label.text.is_empty())
        {
            let style = self
                .color_theme
                .style_for(TextRole::Link, self.color_support);
            if label.text.is_empty() {
                rendered.push_link(style, destination, target.as_ref());
            } else {
                rendered.push(base_style, " (");
                rendered.push_link(style, destination, target.as_ref());
                rendered.push(base_style, ")");
            }
        }
        rendered
    }

    fn start_heading(output: &mut StyledText) {
        if output.text.is_empty() {
            return;
        }
        if output.text.ends_with('\n') {
            // Normalise to exactly one blank line before the heading.
            //
            // Pushing a newline unconditionally used to stack on top of the
            // separator the previous block had already emitted —
            // `End(Paragraph)` writes `\n\n`, and a list writes `\n` from
            // `End(Item)` plus `\n` from `End(List)` — so every heading ended
            // up preceded by `\n\n\n`, i.e. two blank lines.
            let content_len = output.text.trim_end_matches('\n').len();
            output.truncate(content_len);
            output.plain("\n\n");
        } else {
            // Mid-line (e.g. after a blockquote's "│ " prefix): just break
            // the line, exactly as before — normalising here would insert a
            // blank row that never used to exist.
            output.plain("\n");
        }
    }

    fn start_quote(&self, state: &mut RenderState, output: &mut StyledText) {
        state.quote += 1;
        state.push_style(self.color_theme, self.color_support, TextRole::Quote);
        output.push(
            self.color_theme
                .style_for(TextRole::Quote, self.color_support),
            "> ",
        );
    }

    fn start_item(&self, state: &mut RenderState, output: &mut StyledText) {
        state.parent_item_cols.push(state.item_content_col);
        let indent = state.list_indents.last().copied().unwrap_or(0);
        output.plain(&" ".repeat(indent));

        let marker = match state.list_stack.last_mut() {
            Some(ListKind::Ordered { next_index }) => {
                let value = *next_index;
                *next_index += 1;
                format!("{value}. ")
            }
            // Unordered items used to render with no marker at all, so a
            // bulleted list came out as a wall of bare lines indistinguishable
            // from consecutive paragraphs. Indentation alone carries nesting;
            // the bullet is what marks the line as a list item.
            Some(ListKind::Unordered) => String::from("\u{2022} "),
            None => String::new(),
        };
        // Content column = marker column + marker width; nested lists and
        // continuation lines align to this. `chars().count()` is the right
        // width here — both marker shapes are single-column characters.
        state.item_content_col = indent + marker.chars().count();
        let role = if matches!(state.list_stack.last(), Some(ListKind::Ordered { .. })) {
            TextRole::OrderedListMarker
        } else {
            TextRole::UnorderedListMarker
        };
        output.push(
            self.color_theme.style_for(role, self.color_support),
            &marker,
        );
    }

    fn finish_code_block(
        &self,
        code_buffer: &str,
        code_language: &str,
        state: &RenderState,
        output: &mut StyledText,
    ) {
        if fence_presentation(code_language) == FencePresentation::Mermaid {
            let prefix = format!(
                "{}{}",
                "> ".repeat(state.quote),
                " ".repeat(state.item_content_col)
            );
            let width = state.max_width.saturating_sub(visible_width(&prefix));
            let rendered = state
                .code_block_complete
                .then(|| mermaid::render(code_buffer, width, self.color_theme, self.color_support));
            let block = match rendered {
                Some(Ok(diagram)) => diagram,
                result => {
                    let mut fallback = StyledText::default();
                    if let Some(Err(error)) = result {
                        let mut notice = StyledText::default();
                        notice.push(
                            self.color_theme
                                .style_for(TextRole::Secondary, self.color_support),
                            &format!("Mermaid source shown: {error}."),
                        );
                        for (row, _) in
                            text_layout::wrap_line(&notice, 0..notice.text.len(), width.max(1), 0)
                        {
                            fallback.append(&row);
                            fallback.plain("\n");
                        }
                    }
                    fallback.append(
                        &self.highlight_styled(&mermaid::safe_source(code_buffer), code_language),
                    );
                    fallback
                }
            };
            if !prefix.is_empty()
                && output.text.ends_with(&prefix)
                && output.text.rsplit('\n').next() == Some(prefix.as_str())
            {
                output.truncate(output.text.len() - prefix.len());
            }
            if !output.text.is_empty() && !output.text.ends_with('\n') {
                output.plain("\n");
            }
            let mut offset = 0;
            for line in block.text.lines() {
                output.plain(&prefix);
                output.append_range(&block, offset..offset + line.len());
                output.plain("\n");
                offset += line.len() + 1;
            }
        } else {
            output.append(&self.highlight_styled(code_buffer, code_language));
        }
        if !output.text.ends_with('\n') {
            output.plain("\n");
        }
        output.plain("\n");
    }

    fn push_text(
        &self,
        text: &str,
        state: &mut RenderState,
        output: &mut StyledText,
        code_buffer: &mut String,
        in_code_block: bool,
    ) {
        if in_code_block {
            code_buffer.push_str(text);
        } else {
            state.append_text(output, text);
        }
    }

    fn highlight_styled(&self, code: &str, language: &str) -> StyledText {
        code_theme::highlight(
            code,
            language,
            self.color_theme.light_background,
            self.color_support,
        )
        .unwrap_or_else(|| StyledText::from_ansi(code))
    }

    #[must_use]
    pub fn highlight_code(&self, code: &str, language: &str) -> String {
        let highlighted = self.highlight_styled(code, language);
        let mut output = String::new();
        highlighted.write_ansi_lines(&mut output);
        output
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct MarkdownStreamState {
    pending: String,
}

impl MarkdownStreamState {
    pub(crate) fn pending_source(&self) -> &str {
        &self.pending
    }

    #[must_use]
    pub(crate) fn push(&mut self, renderer: &TerminalRenderer, delta: &str) -> Option<StyledText> {
        self.pending.push_str(delta);
        let split = find_stream_safe_boundary(&self.pending)?;
        let ready = renderer.render_markdown_styled_with_width(
            &self.pending[..split],
            query_terminal_width().saturating_sub(2),
        );
        self.pending.drain(..split);
        Some(ready)
    }

    #[must_use]
    pub(crate) fn flush(&mut self, renderer: &TerminalRenderer) -> Option<StyledText> {
        if self.pending.trim().is_empty() {
            self.pending.clear();
            None
        } else {
            let pending = std::mem::take(&mut self.pending);
            Some(renderer.render_markdown_styled_with_width(
                &pending,
                query_terminal_width().saturating_sub(2),
            ))
        }
    }
}

/// Ordinary source stays borrowed; Mermaid owns its diagnostic escaping.
#[inline]
fn markdown_source(markdown: &str) -> std::borrow::Cow<'_, str> {
    if StyledText::needs_decoding(markdown) {
        std::borrow::Cow::Owned(decode_markdown_source(markdown))
    } else {
        std::borrow::Cow::Borrowed(markdown)
    }
}

/// Preserve diagram source until its validator can reject and visibly escape
/// unsafe labels. Only control-bearing documents need this additional parse.
#[cold]
fn decode_markdown_source(markdown: &str) -> String {
    let mut output = String::with_capacity(markdown.len());
    let mut offset = 0;
    for (event, range) in Parser::new_ext(markdown, Options::all()).into_offset_iter() {
        let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = event else {
            continue;
        };
        if !mermaid::is_mermaid(&info) {
            continue;
        }
        output.push_str(&StyledText::plain_source(&markdown[offset..range.start]));
        output.push_str(&markdown[range.clone()]);
        offset = range.end;
    }
    output.push_str(&StyledText::plain_source(&markdown[offset..]));
    output
}

/// Pre-process raw markdown so that fenced code blocks whose body contains
/// fence markers of equal or greater length are wrapped with a longer fence.
///
/// LLMs frequently emit triple-backtick code blocks that contain triple-backtick
/// examples.  `CommonMark` (and pulldown-cmark) treats the inner marker as the
/// closing fence, breaking the render.  This function detects the situation and
/// upgrades the outer fence to use enough backticks (or tildes) that the inner
/// markers become ordinary content.
#[allow(
    clippy::too_many_lines,
    clippy::items_after_statements,
    clippy::manual_repeat_n,
    clippy::manual_str_repeat
)]
fn normalize_nested_fences(markdown: &str) -> String {
    // A fence line is either "labeled" (has an info string ⇒ always an opener)
    // or "bare" (no info string ⇒ could be opener or closer).
    #[derive(Debug, Clone)]
    struct FenceLine {
        char: char,
        len: usize,
        has_info: bool,
        indent: usize,
    }

    fn parse_fence_line(line: &str) -> Option<FenceLine> {
        let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
        let indent = trimmed.chars().take_while(|c| *c == ' ').count();
        if indent > 3 {
            return None;
        }
        let rest = &trimmed[indent..];
        let ch = rest.chars().next()?;
        if ch != '`' && ch != '~' {
            return None;
        }
        let len = rest.chars().take_while(|c| *c == ch).count();
        if len < 3 {
            return None;
        }
        let after = &rest[len..];
        if ch == '`' && after.contains('`') {
            return None;
        }
        let has_info = !after.trim().is_empty();
        Some(FenceLine {
            char: ch,
            len,
            has_info,
            indent,
        })
    }

    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    // Handle final line that may lack trailing newline.
    // split_inclusive already keeps the original chunks, including a
    // final chunk without '\n' if the input doesn't end with one.

    // First pass: classify every line.
    let fence_info: Vec<Option<FenceLine>> = lines.iter().map(|l| parse_fence_line(l)).collect();

    // Second pass: pair openers with closers using a stack, recording
    // (opener_idx, closer_idx) pairs plus the max fence length found between
    // them.
    struct StackEntry {
        line_idx: usize,
        fence: FenceLine,
    }

    let mut stack: Vec<StackEntry> = Vec::new();
    // Paired blocks: (opener_line, closer_line, max_inner_fence_len)
    let mut pairs: Vec<(usize, usize, usize)> = Vec::new();

    for (i, fi) in fence_info.iter().enumerate() {
        let Some(fl) = fi else { continue };

        if fl.has_info {
            // Labeled fence ⇒ always an opener.
            stack.push(StackEntry {
                line_idx: i,
                fence: fl.clone(),
            });
        } else {
            // Bare fence ⇒ try to close the top of the stack if compatible.
            let closes_top = stack
                .last()
                .is_some_and(|top| top.fence.char == fl.char && fl.len >= top.fence.len);
            if closes_top {
                let opener = stack.pop().unwrap();
                // Find max fence length of any fence line strictly between
                // opener and closer (these are the nested fences).
                let inner_max = fence_info[opener.line_idx + 1..i]
                    .iter()
                    .filter_map(|fi| fi.as_ref().map(|f| f.len))
                    .max()
                    .unwrap_or(0);
                pairs.push((opener.line_idx, i, inner_max));
            } else {
                // Treat as opener.
                stack.push(StackEntry {
                    line_idx: i,
                    fence: fl.clone(),
                });
            }
        }
    }

    // Determine which lines need rewriting.  A pair needs rewriting when
    // its opener length <= max inner fence length.
    struct Rewrite {
        char: char,
        new_len: usize,
        indent: usize,
    }
    let mut rewrites: std::collections::HashMap<usize, Rewrite> = std::collections::HashMap::new();

    for (opener_idx, closer_idx, inner_max) in &pairs {
        let opener_fl = fence_info[*opener_idx].as_ref().unwrap();
        if opener_fl.len <= *inner_max {
            let new_len = inner_max + 1;
            let info_part = {
                let trimmed = lines[*opener_idx]
                    .trim_end_matches('\n')
                    .trim_end_matches('\r');
                let rest = &trimmed[opener_fl.indent..];
                rest[opener_fl.len..].to_string()
            };
            rewrites.insert(
                *opener_idx,
                Rewrite {
                    char: opener_fl.char,
                    new_len,
                    indent: opener_fl.indent,
                },
            );
            let closer_fl = fence_info[*closer_idx].as_ref().unwrap();
            rewrites.insert(
                *closer_idx,
                Rewrite {
                    char: closer_fl.char,
                    new_len,
                    indent: closer_fl.indent,
                },
            );
            // Store info string only in the opener; closer keeps the trailing
            // portion which is already handled through the original line.
            // Actually, we rebuild both lines from scratch below, including
            // the info string for the opener.
            let _ = info_part; // consumed in rebuild
        }
    }

    if rewrites.is_empty() {
        return markdown.to_string();
    }

    // Rebuild.
    let mut out = String::with_capacity(markdown.len() + rewrites.len() * 4);
    for (i, line) in lines.iter().enumerate() {
        if let Some(rw) = rewrites.get(&i) {
            let fence_str: String = std::iter::repeat(rw.char).take(rw.new_len).collect();
            let indent_str: String = std::iter::repeat(' ').take(rw.indent).collect();
            // Recover the original info string (if any) and trailing newline.
            let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
            let fi = fence_info[i].as_ref().unwrap();
            let info = &trimmed[fi.indent + fi.len..];
            let trailing = &line[trimmed.len()..];
            out.push_str(&indent_str);
            out.push_str(&fence_str);
            out.push_str(info);
            out.push_str(trailing);
        } else {
            out.push_str(line);
        }
    }
    out
}

fn find_stream_safe_boundary(markdown: &str) -> Option<usize> {
    let mut open_fence: Option<FenceMarker> = None;
    let mut last_boundary = None;

    for (offset, line) in markdown.split_inclusive('\n').scan(0usize, |cursor, line| {
        let start = *cursor;
        *cursor += line.len();
        Some((start, line))
    }) {
        let line_without_newline = line.trim_end_matches('\n');
        if let Some(opener) = open_fence {
            if line_closes_fence(line_without_newline, opener) {
                open_fence = None;
                last_boundary = Some(offset + line.len());
            }
            continue;
        }

        if let Some(opener) = parse_fence_opener(line_without_newline) {
            open_fence = Some(opener);
            continue;
        }

        if line_without_newline.trim().is_empty() {
            last_boundary = Some(offset + line.len());
        }
    }

    mermaid::stream_boundary(markdown, last_boundary)
}

/// Shared presentation choice for canonical blocks and disposable live previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FencePresentation {
    Source,
    Mermaid,
}

#[inline]
fn fence_presentation(info: &str) -> FencePresentation {
    if mermaid::is_mermaid(info) {
        FencePresentation::Mermaid
    } else {
        FencePresentation::Source
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FenceMarker {
    character: char,
    length: usize,
}

fn parse_fence_opener(line: &str) -> Option<FenceMarker> {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let character = rest.chars().next()?;
    if character != '`' && character != '~' {
        return None;
    }
    let length = rest.chars().take_while(|c| *c == character).count();
    if length < 3 {
        return None;
    }
    let info_string = &rest[length..];
    if character == '`' && info_string.contains('`') {
        return None;
    }
    Some(FenceMarker { character, length })
}

fn line_closes_fence(line: &str, opener: FenceMarker) -> bool {
    let indent = line.chars().take_while(|c| *c == ' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &line[indent..];
    let length = rest.chars().take_while(|c| *c == opener.character).count();
    if length < opener.length {
        return false;
    }
    rest[length..].chars().all(|c| c == ' ' || c == '\t')
}

/// Stateful processor that prefixes the first line with • (bold) and indents
/// all continuation lines by two spaces so that column 0 is reserved
/// exclusively for status glyphs. A reasoning block leads with its own dim ✻
/// instead, and leaves the • for the answer. Hard-wraps text at the terminal
/// width so the terminal never soft-wraps into column 0. Pure terminal-UI
/// state — shared by the streaming renderers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResponsePosition {
    is_started: bool,
    reasoning: Option<bool>,
    visible_col: usize,
}

impl ResponsePosition {
    pub(crate) fn is_reasoning(self) -> bool {
        self.reasoning.is_some()
    }
}

pub(crate) struct ResponseGlyphState {
    started: bool,
    /// Inside a reasoning block: `Some(false)` until its ✻ lead is drawn.
    reasoning: Option<bool>,
    pub(crate) visible_col: usize,
    max_col: usize,
}

impl ResponseGlyphState {
    pub(crate) fn position(&self, is_new_block: bool) -> ResponsePosition {
        ResponsePosition {
            is_started: self.started,
            reasoning: self.reasoning,
            visible_col: if is_new_block { 0 } else { self.visible_col },
        }
    }

    pub(crate) fn from_position(width: usize, position: ResponsePosition) -> Self {
        let mut state = Self::new(width);
        state.started = position.is_started;
        state.reasoning = position.reasoning;
        state.visible_col = position.visible_col;
        state
    }

    pub(crate) fn new(terminal_width: usize) -> Self {
        Self {
            started: false,
            reasoning: None,
            visible_col: 0,
            // Ensure at least 4 columns to avoid degenerate wrapping.
            max_col: terminal_width.max(4),
        }
    }

    /// The rows that follow are reasoning. Its first row leads with ✻ — the
    /// mark that this is the model thinking, which the spinner's "Thinking..."
    /// says only while it streams — and the response's • stays for the answer.
    pub(crate) fn begin_reasoning(&mut self) {
        self.reasoning = Some(false);
    }

    pub(crate) fn end_reasoning(&mut self) {
        self.reasoning = None;
    }

    /// Apply the current viewport before emitting the next response chunk.
    pub(crate) fn set_width(&mut self, terminal_width: usize) {
        self.max_col = terminal_width.max(4);
    }

    /// Serialize structured response text with its shared wrapping and margin.
    pub(crate) fn apply(&mut self, text: &StyledText) -> String {
        if text.text.is_empty() {
            return String::new();
        }
        let (laid_out, first_glyph) = self.layout_styled(text);
        let mut output = String::with_capacity(laid_out.text.len() + 64);
        // Only direct terminal writes erase the old cursor row. A live canvas
        // consumes the same text/layout without embedding terminal controls.
        if let Some(offset) = first_glyph {
            laid_out.write_ansi(0..offset, &mut output);
            output.push_str("\r\x1b[2K");
            laid_out.write_ansi(offset..laid_out.text.len(), &mut output);
        } else {
            laid_out.write_ansi(0..laid_out.text.len(), &mut output);
        }
        output
    }

    pub(crate) fn apply_styled(&mut self, text: &StyledText) -> StyledText {
        self.layout_styled(text).0
    }

    fn layout_styled(&mut self, text: &StyledText) -> (StyledText, Option<usize>) {
        let mut out = StyledText::default();
        let mut first_glyph = None;
        let mut offset = 0;
        for line in text.text.split_inclusive(['\n', '\r']) {
            let body = line.trim_end_matches(['\n', '\r']);
            if !body.is_empty() {
                let rows = text_layout::wrap_line(
                    text,
                    offset..offset + body.len(),
                    self.max_col - GUTTER_COLS,
                    self.visible_col.saturating_sub(GUTTER_COLS),
                );
                for (index, (row, col)) in rows.into_iter().enumerate() {
                    if index > 0 {
                        out.plain("\n");
                        self.visible_col = 0;
                    }
                    if self.visible_col == 0 {
                        let lead = match &mut self.reasoning {
                            Some(led) if !*led => {
                                *led = true;
                                Some((TextRole::Reasoning, "✻"))
                            }
                            Some(_) => None,
                            None if self.started => None,
                            None => {
                                self.started = true;
                                Some((TextRole::Strong, "•"))
                            }
                        };
                        if let Some((role, glyph)) = lead {
                            first_glyph = Some(out.text.len());
                            out.push(theme().style(role), glyph);
                            out.plain(" ");
                        } else {
                            out.plain(GUTTER);
                        }
                    }
                    out.append(&row);
                    self.visible_col = col + GUTTER_COLS;
                }
            }
            if body.len() < line.len() {
                out.plain(&line[body.len()..]);
                self.visible_col = 0;
            }
            offset += line.len();
        }
        (out, first_glyph)
    }
}

pub(crate) fn query_terminal_width() -> usize {
    crossterm::terminal::size().map_or(80, |(cols, _)| cols as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn live_prose_uses_the_final_markdown_layout() {
        let renderer = TerminalRenderer::default();
        for source in [
            " visible",
            "   **bold** and `inline code`",
            "# heading",
            "> a quote",
            "**Status**\n- first item\n- second item",
            "1. numbered item",
        ] {
            let preview = renderer.render_prose_preview(source, 40).expect(source);
            assert_eq!(
                preview.text,
                renderer.render_markdown_styled_with_width(source, 40).text
            );
        }
        for deferred in [
            "    indented code",
            "  ```rust\nfn main() {}",
            "> ```mermaid\n> graph TD",
            "| Header |",
            "<div>raw HTML</div>",
        ] {
            assert!(
                renderer.render_prose_preview(deferred, 40).is_none(),
                "{deferred}"
            );
        }
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    /// Detect with virtual-terminal processing enabled — the state every
    /// supported terminal is in once `windows_console::enable_vt_processing`
    /// has run at startup, and vacuously true off Windows.
    fn detect(pairs: &[(&str, &str)]) -> ColorSupport {
        ColorSupport::detect_from_env(env(pairs), true)
    }

    #[test]
    fn detects_no_color_when_no_color_env_set() {
        assert_eq!(
            detect(&[("NO_COLOR", "1"), ("TERM", "xterm-256color")]),
            ColorSupport::NoColor
        );
    }

    /// `NO_COLOR` outranks a positive capability declaration, not just `TERM`.
    #[test]
    fn no_color_outranks_colorterm() {
        assert_eq!(
            detect(&[("NO_COLOR", "1"), ("COLORTERM", "truecolor")]),
            ColorSupport::NoColor
        );
    }

    #[test]
    fn empty_no_color_does_not_disable() {
        // The NO_COLOR convention treats an empty value as "not set".
        assert_eq!(
            detect(&[("NO_COLOR", ""), ("TERM", "xterm-256color")]),
            ColorSupport::Ansi256
        );
    }

    #[test]
    fn detects_no_color_when_term_dumb() {
        assert_eq!(detect(&[("TERM", "dumb")]), ColorSupport::NoColor);
    }

    /// An unset `TERM` is a POSIX "no terminal" signal — but on Windows it is
    /// simply the platform convention, so the console's VT state decides.
    /// Reading it as "no color" everywhere is what rendered Windows white.
    #[test]
    fn an_unset_term_follows_the_platform() {
        let expected = if cfg!(windows) {
            ColorSupport::TrueColor
        } else {
            ColorSupport::NoColor
        };
        assert_eq!(detect(&[]), expected);
    }

    /// A Windows console that never got virtual-terminal processing (legacy
    /// conhost) still gets 256-color escapes rather than nothing.
    #[test]
    fn windows_without_vt_falls_back_to_256() {
        let expected = if cfg!(windows) {
            ColorSupport::Ansi256
        } else {
            ColorSupport::NoColor
        };
        assert_eq!(ColorSupport::detect_from_env(env(&[]), false), expected);
    }

    /// `COLORTERM` is a positive capability declaration, so it must be read
    /// before any `TERM`-shaped guess — Windows terminals set it while leaving
    /// `TERM` unset.
    #[test]
    fn colorterm_is_honoured_without_term() {
        assert_eq!(
            detect(&[("COLORTERM", "truecolor")]),
            ColorSupport::TrueColor
        );
    }

    #[test]
    fn detects_truecolor_from_colorterm() {
        assert_eq!(
            detect(&[("TERM", "xterm"), ("COLORTERM", "truecolor")]),
            ColorSupport::TrueColor
        );
        assert_eq!(
            detect(&[("TERM", "xterm"), ("COLORTERM", "24bit")]),
            ColorSupport::TrueColor
        );
    }

    #[test]
    fn detects_truecolor_from_direct_term_suffix() {
        assert_eq!(detect(&[("TERM", "xterm-direct")]), ColorSupport::TrueColor);
    }

    #[test]
    fn detects_256_from_term_suffix() {
        assert_eq!(detect(&[("TERM", "xterm-256color")]), ColorSupport::Ansi256);
        assert_eq!(
            detect(&[("TERM", "screen-256color")]),
            ColorSupport::Ansi256
        );
    }

    #[test]
    fn defaults_to_256_for_unspecified_modern_term() {
        assert_eq!(detect(&[("TERM", "xterm")]), ColorSupport::Ansi256);
    }

    #[test]
    fn no_color_overrides_truecolor_hint() {
        assert_eq!(
            detect(&[
                ("NO_COLOR", "1"),
                ("COLORTERM", "truecolor"),
                ("TERM", "xterm-256color"),
            ]),
            ColorSupport::NoColor
        );
    }

    #[test]
    fn rgb_to_ansi256_maps_cube_corners() {
        assert_eq!(rgb_to_ansi256(0, 0, 0), 16);
        assert_eq!(rgb_to_ansi256(255, 255, 255), 231); // exact white in the fixed cube
        assert_eq!(rgb_to_ansi256(255, 0, 0), 16 + 36 * 5); // pure red
        assert_eq!(rgb_to_ansi256(0, 255, 0), 16 + 6 * 5); // pure green
        assert_eq!(rgb_to_ansi256(0, 0, 255), 16 + 5); // pure blue
    }

    #[test]
    fn rgb_to_ansi256_uses_grayscale_ramp_for_mid_gray() {
        // r==g==b in [9, 248] should land in 232..=255.
        let idx = rgb_to_ansi256(128, 128, 128);
        assert!((232..=255).contains(&idx), "got {idx}");
    }

    #[test]
    fn highlight_code_strips_escapes_when_no_color() {
        let renderer = TerminalRenderer::new().with_color_support(ColorSupport::NoColor);
        let code = "fn main() {}\n";
        let out = renderer.highlight_code(code, "rust");
        assert_eq!(out, code);
    }

    #[test]
    fn highlight_code_emits_only_256_color_when_ansi256() {
        force_test_colors();
        let renderer = TerminalRenderer::new().with_color_support(ColorSupport::Ansi256);
        let out = renderer.highlight_code("fn main() {}\n", "rust");
        // No 24-bit truecolor escape sequence.
        assert!(
            !out.contains("\u{1b}[38;2;"),
            "found truecolor escape in: {out:?}"
        );
        // Does contain 256-color escapes.
        assert!(
            out.contains("\u{1b}[38;5;"),
            "missing 256-color escape in: {out:?}"
        );
    }

    #[test]
    fn highlight_code_emits_truecolor_when_truecolor() {
        force_test_colors();
        let renderer = TerminalRenderer::new().with_color_support(ColorSupport::TrueColor);
        let out = renderer.highlight_code("fn main() {}\n", "rust");
        assert!(
            out.contains("\u{1b}[38;2;"),
            "missing truecolor escape in: {out:?}"
        );
    }
}
