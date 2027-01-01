//! iocraft-based terminal UI for the REPL.
//!
//! **`ReplApp` / `spawn_repl_ui`** — full iocraft REPL component that
//! replaces rustyline for interactive input.  Shows a persistent prompt
//! with spinner overlay.  The coordinator thread reads `InputEvent`s from
//! the returned `ReplHandle` and dispatches turns.
//!
//! # Terminal ownership
//!
//! The host terminal owns committed history, scrolling and selection. All
//! runtime output reaches iocraft through `write_iocraft_output`; iocraft
//! commits that batch before placing the next live editor and its cursor.
//! The live UI holds only current chrome and unfinished output. Prompt shading
//! changes presentation without adding a transcript store or scroll position.
//! A pinned composer while browsing history requires a separate host capability;
//! capturing wheel input in this main-buffer view would create two scroll owners.
//!
//! # ChromeSlot pattern
//!
//! The REPL chrome uses named slots with explicit content ownership.
//! `StatusSlot` and `InputSlot` select their current view; the footer combines
//! permission, task summary and one prioritized tip;
//! `PendingSlot` and `TodoSlot` render their current lists and hide when empty:
//!
//! ```text
//! [PendingSlot]   ← in-flight tools and queued messages
//! [StatusSlot]    ← foreground | background | turn_result | empty
//! [TodoSlot]      ← todo summary and items | empty
//! [AttentionSlot] ← pending human reviews | empty
//! ──── separator ────
//! [InputSlot]     ← text_input | question_panel
//! ──── separator ────
//! [FooterSlot]    ← permission · tasks · one prioritized tip
//! ```

use crate::render::layout_policy::{HistoryPart, LayoutPolicy};
use crate::render::TextRole;
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::render::activity::{ActivityState, ToolActivity};
use crate::render::wake::{
    self, held_by_loop, shared_with_loop, Animating, HeldByLoop, Local, OnInput, ReadOnInput,
    SharedWithLoop, Wake, WakeListener, WakingSender,
};
use engine_events::{EngineState, EscapeAction};
use iocraft::prelude::*;

mod agents;
mod ansi_text;
mod attention;
mod choice_text;
mod footer;
mod input_history;
mod input_trace;
mod layout;
mod prompt_text;
mod queued_message;
mod tasks;
mod updates;
use crate::render::output::{split_lines, OutputOp, Utf8Stream};
use crate::render::styled_text::StyledText;
use ansi_text::{row_text, RichText};
use attention::AttentionSlot;
use choice_text::ChoiceText;
pub(crate) use footer::StatusSource;
use footer::{FooterHints, FooterTips};
use layout::{ansi, ansi_with_style, ChromeLayout, InputLayout, Measurements, Slot};
pub(crate) mod prose_preview;
use prose_preview::{PreviewUpdate, ProsePreview};
use tasks::{TaskBrowser, TaskFocus};
use updates::Updates;

use crate::stderr_capture as stderr_redirect;

// ── ChromeSlot enums ──────────────────────────────────────────────────

/// ChromeSlot: status area above the separator. One variant renders at a time.
///
/// Priority: Foreground > Background > TurnResult > Empty.
#[derive(Clone, Debug, PartialEq, Eq)]
enum StatusSlot {
    /// Running model, tool, or retry activity; input panels own waiting states.
    Active(String),
    /// Task conclusion; shares the footer's event-fed task projection.
    Background {
        full: Arc<StyledText>,
        summary: Arc<StyledText>,
    },
    /// Turn result (tokens/cost/ctx). Cleared when the next turn starts.
    TurnResult(Arc<StyledText>),
    /// Nothing — slot not rendered, saves vertical space.
    Empty,
}

const OUTPUT_CHANNEL_CAPACITY: usize = 512;

/// Spinner cadence while a turn runs.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(80);

/// Icon cadence for visible background work while the prompt is idle.
const BACKGROUND_ANIMATION_INTERVAL: Duration = Duration::from_millis(400);

/// Maximum number of options for DialPad mode (digit-key shortcuts 1–9).
/// Questions with more options auto-route to FuzzySelect.
const DIALPAD_MAX_OPTIONS: usize = 9;

/// Number of visible candidates in the FuzzySelect scroll window.
const FUZZY_WINDOW_SIZE: usize = 11;

// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
// iocraft REPL — replaces rustyline for interactive input
// ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionOptionView {
    pub label: String,
    pub value: String,
    pub description: Option<String>,
    pub recommended: bool,
    /// When true, Right arrow drills into this option (tree navigation).
    pub is_navigable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuestionPromptView {
    /// Identity of this displayed field; answers and dismissal retain it.
    pub question_id: Option<u64>,
    pub presentation: runtime::QuestionPresentation,
    pub title: Option<String>,
    pub description: Option<runtime::PromptText>,
    pub index: usize,
    pub total: usize,
    pub prompt: String,
    pub options: Vec<QuestionOptionView>,
    pub allow_custom_input: bool,
    pub custom_input_hint: Option<String>,
    /// When true, always use FuzzySelect regardless of option count.
    /// Used for config picker and other lists that benefit from search.
    pub force_fuzzy_select: bool,
    /// When set, Left arrow (or Shift+Tab) submits this value as the answer
    /// (← Back).
    pub back_value: Option<String>,
    /// An earlier answer to restore when the user comes back to this
    /// question: the option the cursor starts on, or typed text to refill.
    pub initial_value: Option<String>,
    /// Several options may be chosen: Enter, Space or a digit toggles one, and
    /// Enter on the Submit row below them sends every chosen option.
    pub multi_select: bool,
}

/// The answer a question sends when the user goes back from it.
pub const QUESTION_BACK: &str = "\x00__back__";

/// Marks the one answer string a multi-select dialog sends for all its chosen
/// values. It never leaves the CLI: the prompter turns it back into one answer
/// per value, and typed text can't collide with it.
const MULTI_SELECT_ANSWER: &str = "\x00__multi__";

/// The answer a multi-select dialog sends for `values`.
pub fn multi_select_answer(values: &[String]) -> String {
    format!(
        "{MULTI_SELECT_ANSWER}{}",
        serde_json::to_string(values).unwrap_or_default()
    )
}

/// The values a multi-select answer carries, or `None` for any other answer.
pub fn multi_select_values(answer: &str) -> Option<Vec<String>> {
    serde_json::from_str(answer.strip_prefix(MULTI_SELECT_ANSWER)?).ok()
}

impl QuestionPromptView {
    /// The earlier answer's option when there is one, else the recommended one.
    fn initial_cursor(&self) -> usize {
        self.initial_option()
            .or_else(|| self.options.iter().position(|o| o.recommended))
            .unwrap_or(0)
    }

    fn initial_option(&self) -> Option<usize> {
        let value = self.initial_value.as_deref()?;
        self.options.iter().position(|o| o.value == value)
    }

    /// An earlier answer that was typed rather than picked from the options.
    fn initial_text(&self) -> Option<String> {
        if self.multi_select {
            // A typed answer sent with the chosen options: the value no option has.
            let values = self
                .initial_value
                .as_deref()
                .and_then(multi_select_values)?;
            return values
                .into_iter()
                .find(|value| !self.options.iter().any(|option| &option.value == value));
        }
        self.initial_value
            .clone()
            .filter(|_| self.initial_option().is_none())
    }

    /// The options an earlier multi-select answer chose.
    fn initial_checked(&self) -> BTreeSet<usize> {
        let values = self
            .initial_value
            .as_deref()
            .and_then(multi_select_values)
            .unwrap_or_default();
        self.options
            .iter()
            .enumerate()
            .filter(|(_, option)| values.contains(&option.value))
            .map(|(index, _)| index)
            .collect()
    }

    /// The row below the options that takes a typed answer, when the question
    /// takes one.
    fn custom_row(&self) -> Option<usize> {
        self.allow_custom_input.then_some(self.options.len())
    }

    /// The last row of a short multi-select question. Enter sends the answer
    /// only from there: on an option it chooses, so the key that picks an
    /// option never sends the answer with it.
    fn submit_row(&self) -> Option<usize> {
        self.multi_select
            .then(|| self.options.len() + usize::from(self.allow_custom_input))
    }

    /// The last row the cursor can rest on.
    fn last_row(&self) -> usize {
        self.submit_row()
            .or(self.custom_row())
            .unwrap_or(self.options.len().saturating_sub(1))
    }

    /// What Enter does on `row` of a short multi-select question.
    fn multi_select_enter(
        &self,
        row: usize,
        checked: &BTreeSet<usize>,
        typed: &str,
    ) -> MultiSelectEnter {
        if row < self.options.len() {
            return MultiSelectEnter::Toggle(row);
        }
        if Some(row) == self.custom_row() {
            return match self.submit_row() {
                Some(submit) if !typed.trim().is_empty() => MultiSelectEnter::GoTo(submit),
                _ => MultiSelectEnter::Stay,
            };
        }
        self.multi_answer(checked, typed)
            .map_or(MultiSelectEnter::Stay, MultiSelectEnter::Send)
    }

    /// What a multi-select question sends: the chosen options plus any typed
    /// answer. `None` when that is nothing at all.
    fn multi_answer(&self, checked: &BTreeSet<usize>, typed: &str) -> Option<String> {
        let mut values: Vec<String> = checked
            .iter()
            .filter_map(|&index| self.options.get(index))
            .map(|option| option.value.clone())
            .collect();
        let typed = typed.trim();
        if !typed.is_empty() {
            values.push(typed.to_string());
        }
        (!values.is_empty()).then(|| multi_select_answer(&values))
    }
}

/// What Enter does on a row of a short multi-select question.
#[derive(Debug, PartialEq, Eq)]
enum MultiSelectEnter {
    /// Choose this option, or take it out again.
    Toggle(usize),
    /// Move to this row: a typed answer is finished, not sent.
    GoTo(usize),
    /// Send this answer.
    Send(String),
    /// Nothing is chosen or typed yet.
    Stay,
}

/// Add `index` to the chosen options, or take it out again.
fn toggle_choice(checked: &mut BTreeSet<usize>, index: usize) {
    if !checked.remove(&index) {
        checked.insert(index);
    }
}

/// A multi-select row's mark: filled when chosen.
fn choice_mark(chosen: bool) -> &'static str {
    if chosen {
        "\u{2611} "
    } else {
        "\u{2610} "
    }
}

/// ChromeSlot: primary interaction area between the two separators.
/// Exactly one variant renders at a time.
#[derive(Clone, Debug)]
enum InputSlot {
    /// Normal text input with ❯ prompt.
    TextInput,
    /// ≤9 options, digit-key shortcut per item (tool approval, init).
    /// Named after a phone dial pad — the constraint is self-evident.
    DialPad(QuestionPromptView),
    /// Filterable list with scroll window (model picker, session switch).
    /// Auto-selected when options.len() > DIALPAD_MAX_OPTIONS.
    FuzzySelect(FuzzySelectState),
}

#[derive(Clone, Debug)]
struct FuzzySelectState {
    question: QuestionPromptView,
    filter: String,
    /// Indices into `question.options` that match the current filter.
    filtered: Vec<usize>,
    /// Index into `filtered` of the currently highlighted item.
    cursor: usize,
    /// Scroll offset — first visible row in the filtered list.
    scroll: usize,
    /// Options chosen so far in a multi-select question.
    checked: BTreeSet<usize>,
}

impl FuzzySelectState {
    fn new(question: QuestionPromptView) -> Self {
        let filtered: Vec<usize> = (0..question.options.len()).collect();
        let cursor = question.initial_cursor();
        let checked = question.initial_checked();
        let scroll = cursor.saturating_sub(FUZZY_WINDOW_SIZE / 2);
        let filter = question
            .initial_text()
            .filter(|_| question.allow_custom_input)
            .unwrap_or_default();
        let mut state = Self {
            question,
            filter,
            filtered,
            cursor,
            scroll,
            checked,
        };
        if !state.filter.is_empty() {
            state.apply_filter();
        }
        state
    }

    fn apply_filter(&mut self) {
        let lower = self.filter.to_ascii_lowercase();
        self.filtered = self
            .question
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| lower.is_empty() || o.label.to_ascii_lowercase().contains(&lower))
            .map(|(i, _)| i)
            .collect();
        self.cursor = 0;
        self.scroll = 0;
    }

    fn move_up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        }
    }

    fn move_down(&mut self) {
        if !self.filtered.is_empty() {
            // A multi-select list has its Submit row below the last option.
            let last = self.filtered.len() - usize::from(!self.question.multi_select);
            self.cursor = (self.cursor + 1).min(last);
            if self.cursor < self.filtered.len() && self.cursor >= self.scroll + FUZZY_WINDOW_SIZE {
                self.scroll = self.cursor + 1 - FUZZY_WINDOW_SIZE;
            }
        }
    }

    /// Whether the cursor is on a multi-select list's Submit row. With no
    /// option left to choose, Enter can only mean sending.
    fn on_submit_row(&self) -> bool {
        self.question.multi_select && self.cursor >= self.filtered.len()
    }

    fn selected_value(&self) -> Option<String> {
        self.selected_option().map(|option| option.value.clone())
    }

    /// Choose or unchoose the highlighted option.
    fn toggle(&mut self) {
        if let Some(&index) = self.filtered.get(self.cursor) {
            toggle_choice(&mut self.checked, index);
        }
    }

    /// What Enter does; `Some` is an answer to send. A single-choice question
    /// sends the highlighted option, or the typed filter when it matches
    /// nothing and the question takes typed answers. A multi-select question
    /// chooses the highlighted option instead, and sends its chosen options
    /// (with such a typed answer) from the Submit row.
    fn enter(&mut self) -> Option<String> {
        if self.question.multi_select && !self.on_submit_row() {
            self.toggle();
            return None;
        }
        let typed = self.filter.trim();
        let typed = if self.question.allow_custom_input && self.filtered.is_empty() {
            typed
        } else {
            ""
        };
        if self.question.multi_select {
            return self.question.multi_answer(&self.checked, typed);
        }
        self.selected_value()
            .or_else(|| (!typed.is_empty()).then(|| typed.to_string()))
    }

    fn selected_option(&self) -> Option<&QuestionOptionView> {
        self.filtered
            .get(self.cursor)
            .and_then(|&i| self.question.options.get(i))
    }

    fn format_panel(&self) -> String {
        let mut lines = Vec::new();
        let theme = crate::render::theme();
        let support = crate::render::ColorSupport::detect();
        let caption = ChoiceText::new(theme, support, false);
        let total = self.filtered.len();
        if self.filter.is_empty() {
            lines.push(format!(
                "{}{}",
                caption.muted(&format!("{}  ", crate::cli::format::plural(total, "item"))),
                self.question.prompt
            ));
        } else {
            lines.push(format!(
                "{}{}{}{}{}",
                caption.muted(&format!("{}  ", crate::cli::format::plural(total, "match"))),
                self.question.prompt,
                caption.muted(" (filter: "),
                self.filter,
                caption.muted(")"),
            ));
        }
        let end = (self.scroll + FUZZY_WINDOW_SIZE).min(self.filtered.len());
        for (vi, &oi) in self.filtered[self.scroll..end].iter().enumerate() {
            let abs_vi = self.scroll + vi;
            let option = &self.question.options[oi];
            let selector = if abs_vi == self.cursor { ">" } else { " " };
            let choice = ChoiceText::new(theme, support, abs_vi == self.cursor);
            let marker = if option.recommended {
                choice.muted(" (recommended)")
            } else {
                String::new()
            };
            let mark = if self.question.multi_select {
                choice_mark(self.checked.contains(&oi))
            } else {
                ""
            };
            lines.push(format!(
                "{}{}{marker}",
                choice.prefix(&format!("{selector} {mark}")),
                choice.body(&option.label)
            ));
        }
        if end < self.filtered.len() {
            lines.push(caption.muted(&format!("  … {} more", self.filtered.len() - end)));
        }
        if self.question.multi_select {
            lines.push(submit_row_line(
                support,
                self.on_submit_row(),
                self.checked.len(),
            ));
            lines.push(caption.muted("  Enter/Space choose \u{00b7} [Submit] sends"));
        }
        if self.question.allow_custom_input && !self.filter.is_empty() && self.filtered.is_empty() {
            let hint = self
                .question
                .custom_input_hint
                .as_deref()
                .filter(|hint| !hint.is_empty())
                .unwrap_or("no match — press Enter to use what you typed");
            lines.push(caption.muted(&format!("  {hint}")));
        }
        lines.join("\n")
    }
}

/// A tool call shown as a running (yellow) card in the staging overlay,
/// keyed by `tool_use_id`. Only in-flight calls live here: on completion the
/// card is removed and the finished (green/red) card is written to scrollback
/// by the render engine on the ordered `output` channel — the staging overlay
/// never commits permanent content. Keyed by id (not FIFO) because a denied
/// tool can finish without ever having a running phase, and lookups by id stay
/// correct under missing/out-of-order events.
#[derive(Clone, Debug)]
pub struct ToolCard {
    pub id: String,
    name: String,
    input: String,
    status: crate::cli::format::ToolStatus,
    content: Arc<crate::cli::format::ToolCardContent>,
}

impl ToolCard {
    fn new(id: String, name: &str, input: &str) -> Self {
        Self {
            id,
            name: crate::cli::format::ToolKind::visible_name(name).to_string(),
            input: input.to_string(),
            status: crate::cli::format::ToolStatus::Queued,
            // Parsing and syntax highlighting happen once per tool event,
            // never on spinner ticks or keystrokes. Layout still adapts on resize.
            content: Arc::new(crate::cli::format::tool_call_start_content(name, input)),
        }
    }
}

#[derive(Clone, Debug)]
pub enum UiCommand {
    /// Stop the render loop even when shutdown originates outside its input UI.
    Shutdown,
    PermissionMode(engine_events::PermissionMode),
    PromptAccepted(String),
    AgentDirectory(Result<serde_json::Value, String>),
    Attention(Arc<engine_events::AttentionState>),
    /// Session-owned reviews are independent of transient task attention.
    SetReviews(AttentionSlot),
    BackgroundTask(engine_events::BackgroundTaskEvent),
    BackgroundTaskError(String),
    OpenTasks,
    ToolQueued {
        id: String,
        name: String,
        input: String,
    },
    ShowQuestion(QuestionPromptView, QuestionOwner),
    /// Clear the question on screen; with an owner, only that owner's.
    ClearQuestion {
        owner: Option<QuestionOwner>,
        question_id: Option<u64>,
    },
    ShowInteraction(InteractionFocus, QuestionPromptView),
    CloseInteraction,
    SetTurnResult {
        text: Arc<StyledText>,
        turn: u32,
        /// The work this line reports on: [`ActivityState::lifecycle`]'s
        /// count when it was sent.
        work: u64,
    },
    SetTip(engine_core::Tip),
    SetCacheTip(CacheTip),
    /// A persistent tip owned by `source`; `None` clears it.
    SetStatusTip(StatusSource, Option<engine_core::Tip>),
    /// Where the workspace is, `repo ⎇ branch`, for the footer.
    SetWorkspacePosition(Option<String>),
    BeginTurn,
    /// Update the `TodoSlot` panel with the current todo list.
    UpdateTodos(Vec<runtime::Todo>),
    /// A tool call started — append a running (yellow) card to the pending
    /// overlay, in arrival order relative to queued messages.
    ToolStarted {
        id: String,
        name: String,
        input: String,
    },
    /// A tool call finished — remove the matching running card from the
    /// overlay. The finished card's permanent content is written to scrollback
    /// by the render engine (ordered `output` channel), NOT here: this only
    /// clears the transient overlay entry.
    ToolFinished {
        id: String,
    },
    /// Upsert by identity: queued → steering preserves its place among tools.
    InputUpsert {
        id: u64,
        display: String,
        is_human: bool,
        delivery: engine_events::InputDelivery,
    },
    InputRemove(u64),
    Escape(EscapeAction),
}

shared_with_loop! {
    #[derive(Clone)]
    pub struct UiCommandSender {
        tx: WakingSender<UiCommand>,
        activity: ActivityState,
    }
}

/// Who opened the question on screen. A question the turn asks always takes
/// the slot over one the REPL opened (a slash-command picker), and the REPL is
/// told with [`InputEvent::QuestionSuperseded`], so an answer always reaches
/// the owner of what was on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionOwner {
    Inspector,
    Turn,
    Repl,
    Interaction,
}

impl UiCommandSender {
    pub fn permission_mode(&self, mode: engine_events::PermissionMode) {
        self.send(UiCommand::PermissionMode(mode));
    }

    pub fn prompt_accepted(&self, text: String) {
        self.send(UiCommand::PromptAccepted(text));
    }

    pub fn shutdown(&self) {
        self.send(UiCommand::Shutdown);
    }

    fn send(&self, command: UiCommand) {
        self.tx.send(command);
    }

    pub fn agent_directory(&self, result: Result<serde_json::Value, String>) {
        self.send(UiCommand::AgentDirectory(result));
    }

    pub fn attention(&self, state: Arc<engine_events::AttentionState>) {
        self.send(UiCommand::Attention(state));
    }
    pub fn open_tasks(&self) {
        self.send(UiCommand::OpenTasks);
    }

    pub fn background_task(&self, event: engine_events::BackgroundTaskEvent) {
        self.send(UiCommand::BackgroundTask(event));
    }
    pub fn background_task_error(&self, message: String) {
        self.send(UiCommand::BackgroundTaskError(message));
    }
    pub fn tool_queued(&self, id: &str, name: &str, input: &str) {
        self.send(UiCommand::ToolQueued {
            id: id.to_string(),
            name: name.to_string(),
            input: input.to_string(),
        });
    }
    pub fn show_question(&self, question: QuestionPromptView) {
        self.send(UiCommand::ShowQuestion(question, QuestionOwner::Repl));
    }

    pub fn show_inspector(&self, question: QuestionPromptView) {
        self.send(UiCommand::ShowQuestion(question, QuestionOwner::Inspector));
    }

    /// Show a question the running turn asks.
    pub fn show_turn_question(&self, question: QuestionPromptView) {
        self.send(UiCommand::ShowQuestion(question, QuestionOwner::Turn));
    }

    pub fn clear_question(&self) {
        self.send(UiCommand::ClearQuestion {
            owner: None,
            question_id: None,
        });
    }

    pub fn resolve_question(&self, question_id: u64) {
        self.send(UiCommand::ClearQuestion {
            owner: Some(QuestionOwner::Turn),
            question_id: Some(question_id),
        });
    }

    pub(crate) fn show_interaction(&self, focus: InteractionFocus, question: QuestionPromptView) {
        self.send(UiCommand::ShowInteraction(focus, question));
    }

    pub(crate) fn close_interaction(&self) {
        self.send(UiCommand::CloseInteraction);
    }

    pub(crate) fn set_reviews(
        &self,
        snapshot: Option<&engine_events::InteractionSnapshot>,
        focused: Option<&engine_events::Interaction>,
    ) {
        self.send(UiCommand::SetReviews(AttentionSlot::select(
            snapshot, focused,
        )));
    }

    pub(crate) fn set_turn_result(&self, text: &crate::render::StyledLine, turn: u32) {
        self.send(UiCommand::SetTurnResult {
            text: Arc::new(text.structured()),
            turn,
            work: self.activity.lifecycle().1,
        });
    }

    pub(crate) fn set_tip(&self, tip: engine_core::Tip) {
        self.send(UiCommand::SetTip(tip));
    }

    pub(crate) fn begin_turn(&self) {
        self.send(UiCommand::BeginTurn);
    }

    pub(crate) fn set_cache_tip(&self, tip: CacheTip) {
        self.send(UiCommand::SetCacheTip(tip));
    }

    pub(crate) fn set_status_tip(&self, source: StatusSource, tip: Option<engine_core::Tip>) {
        self.send(UiCommand::SetStatusTip(source, tip));
    }

    pub(crate) fn set_workspace_position(&self, label: Option<String>) {
        self.send(UiCommand::SetWorkspacePosition(label));
    }

    pub fn update_todos(&self, todos: Vec<runtime::Todo>) {
        self.send(UiCommand::UpdateTodos(todos));
    }

    pub fn tool_started(&self, id: &str, name: &str, input: &str) {
        self.send(UiCommand::ToolStarted {
            id: id.to_string(),
            name: name.to_string(),
            input: input.to_string(),
        });
    }

    pub fn tool_finished(&self, id: &str) {
        self.send(UiCommand::ToolFinished { id: id.to_string() });
    }

    pub fn pending_input(
        &self,
        input: engine_events::InputView,
        delivery: engine_events::InputDelivery,
    ) {
        let display = queued_message::preview(input.display, input.source);
        self.send(UiCommand::InputUpsert {
            id: input.id,
            display,
            is_human: input.source == engine_events::InputSource::Human,
            delivery,
        });
    }

    pub fn pending_input_remove(&self, id: u64) {
        self.send(UiCommand::InputRemove(id));
    }

    pub(crate) fn escape_action(&self, action: EscapeAction) {
        self.send(UiCommand::Escape(action));
    }
}

/// Submit the currently selected DialPad option. Shared by Enter key
/// and digit-key shortcut paths (DRY).
fn submit_dialpad_selection(
    question: &QuestionPromptView,
    selected_index: usize,
    input_tx: &SyncSender<InputEvent>,
    focus: Option<InteractionFocus>,
) {
    if let Some(option) = question.options.get(selected_index) {
        send_question_answer(input_tx, option.value.clone(), focus, question.question_id);
    }
}

fn send_question_answer(
    input_tx: &SyncSender<InputEvent>,
    answer: String,
    focus: Option<InteractionFocus>,
    question_id: Option<u64>,
) {
    let event = match focus {
        Some(focus) => InputEvent::InteractionAnswer { focus, answer },
        None => InputEvent::QuestionAnswer {
            question_id,
            text: answer,
        },
    };
    let _ = input_tx.send(event);
}

// ---------------------------------------------------------------------------
// Paste placeholder helpers (CC-style [Pasted text #N +M lines] placeholders)
// ---------------------------------------------------------------------------

/// Paste length (in characters) at or below which a paste is inserted
/// literally instead of collapsed into a placeholder. Mirrors Claude Code's
/// `PASTE_THRESHOLD` (800).
const PASTE_PLACEHOLDER_CHAR_THRESHOLD: usize = 800;

/// Line count above which a paste collapses into a placeholder regardless of
/// length. Mirrors Claude Code's `maxLines` default (2): 1–2 line pastes stay
/// literal, 3+ lines become a placeholder.
const PASTE_PLACEHOLDER_MAX_LINES: usize = 2;

/// Decide whether a paste should be shown as a compact `[Pasted text #N]`
/// placeholder (true) or inserted into the input box literally (false).
///
/// Matches Claude Code: only long (> 800 chars) or multi-line (> 2 lines)
/// pastes collapse into a placeholder; short single-/double-line pastes are
/// inserted verbatim so the box shows exactly what was pasted. `text` is
/// expected to be newline-normalized already.
fn should_use_paste_placeholder(text: &str) -> bool {
    let newline_count = text.chars().filter(|&c| c == '\n').count();
    text.chars().count() > PASTE_PLACEHOLDER_CHAR_THRESHOLD
        || newline_count >= PASTE_PLACEHOLDER_MAX_LINES
}

/// Normalize pasted line endings to `\n`.
fn normalize_paste_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Format a placeholder reference for pasted text.
/// Matches the CC convention so history/session files are compatible.
fn format_paste_placeholder(id: u32, text: &str) -> String {
    let newline_count = text.chars().filter(|&c| c == '\n').count();
    if newline_count == 0 {
        format!("[Pasted text #{id}]")
    } else {
        format!("[Pasted text #{id} +{newline_count} lines]")
    }
}

/// Apply a paste to a text buffer, shared by the `TextInput.on_paste` handler
/// and the DialPad custom-input row so bracketed / multi-line paste behaves
/// identically in both. Normalizes line endings, then either inserts the paste
/// literally (short single-/double-line) or registers it in `store` under a
/// fresh id and appends a compact `[Pasted text #N +M lines]` placeholder (long
/// or multi-line) that `expand_paste_placeholders` restores at submit time.
/// Returns the new buffer contents.
fn apply_paste_to_buffer(
    current: &str,
    pasted: &str,
    next_id: &mut u32,
    store: &mut std::collections::HashMap<u32, String>,
) -> String {
    let pasted = normalize_paste_newlines(pasted);
    if !should_use_paste_placeholder(&pasted) {
        return format!("{current}{pasted}");
    }
    let id = *next_id;
    *next_id += 1;
    let placeholder = format_paste_placeholder(id, &pasted);
    store.insert(id, pasted);
    if current.is_empty() {
        placeholder
    } else {
        format!("{current}{placeholder}")
    }
}

/// Placeholders a `paste_store` entry can stand behind: a collapsed text paste
/// (`[Pasted text #N ...]`) and a pasted image (`[Image #N]`, whose entry is the
/// image's `@` reference).
const PASTE_PLACEHOLDER_PREFIXES: [&str; 2] = ["[Pasted text #", "[Image #"];

/// The earliest placeholder prefix in `text` and its offset.
fn next_paste_placeholder(text: &str) -> Option<(usize, &'static str)> {
    PASTE_PLACEHOLDER_PREFIXES
        .iter()
        .filter_map(|prefix| text.find(prefix).map(|at| (at, *prefix)))
        .min_by_key(|(at, _)| *at)
}

/// Insert an `[Image #N]` placeholder for the pasted image at `cursor`. It
/// expands to the image's `@` reference on submit, through the same store and
/// expansion as a collapsed text paste.
fn insert_image_placeholder(
    current: &str,
    cursor: usize,
    path: &std::path::Path,
    next_id: &mut u32,
    store: &mut std::collections::HashMap<u32, String>,
) -> TextInputEdit {
    let id = *next_id;
    *next_id += 1;
    store.insert(id, crate::clipboard_image::reference(path));
    let before = &current[..cursor];
    let insertion = format!(
        "{}[Image #{id}] ",
        crate::clipboard_image::separator_before(before)
    );
    TextInputEdit {
        value: format!("{before}{insertion}{}", &current[cursor..]),
        cursor_offset: cursor + insertion.len(),
    }
}

/// Replace paste placeholders with the text they stand for.
///
/// Scans left to right and copies each placeholder's replacement into a fresh
/// output buffer. Inserted text is never re-scanned, so a stored paste whose
/// own text happens to contain a `[Pasted text #N]` string can never cause an
/// infinite loop (it is emitted verbatim, not re-expanded).
///
/// Returns the expanded text and the byte ranges each paste occupies in it.
fn expand_paste_placeholders(
    input: &str,
    store: &std::collections::HashMap<u32, String>,
) -> (String, Vec<std::ops::Range<usize>>) {
    let mut pasted = Vec::new();
    if store.is_empty() || next_paste_placeholder(input).is_none() {
        return (input.to_string(), pasted);
    }
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((rel_start, placeholder_prefix)) = next_paste_placeholder(rest) {
        result.push_str(&rest[..rel_start]);
        let after_prefix = &rest[rel_start + placeholder_prefix.len()..];

        let id_end = after_prefix.find(|c: char| !c.is_ascii_digit());
        let matched = id_end.and_then(|id_end| {
            if id_end == 0 {
                return None;
            }
            let id = after_prefix[..id_end].parse::<u32>().ok()?;
            let tail = &after_prefix[id_end..];
            let close = tail.find(']')?;
            let real_text = store.get(&id)?;
            Some((id_end + close + 1, real_text))
        });

        if let Some((consumed_after_prefix, real_text)) = matched {
            pasted.push(result.len()..result.len() + real_text.len());
            result.push_str(real_text);
            rest = &after_prefix[consumed_after_prefix..];
        } else {
            result.push_str(placeholder_prefix);
            rest = after_prefix;
        }
    }
    result.push_str(rest);
    pasted.retain(|range| !range.is_empty());
    (result, pasted)
}

/// What Enter sends for the input `value`: nothing for a blank line, an exit
/// request for an exit command, otherwise the text with its pastes expanded.
/// The exit check reads the expanded text, so an exit command inside a paste
/// shown as a placeholder ends the session like a typed one.
fn enter_key_event_for_value(
    value: &str,
    store: &std::collections::HashMap<u32, String>,
) -> Option<InputEvent> {
    if value.trim().is_empty() {
        return None;
    }

    // Strip trailing newline(s): the multiline TextInput inserts a `\n`
    // for the Enter keypress that submits, and that keystroke can land in
    // the value before this handler reads it — leaving a spurious trailing
    // newline on the submitted/queued text. Internal newlines (a real
    // multi-line message) are preserved; only the submit-newline tail is
    // removed. SSOT: fixing it here cleans the idle-turn prompt, the queued
    // text, and therefore what ↑ recalls, all at once.
    let (text, pasted) = expand_paste_placeholders(value.trim_end_matches('\n'), store);
    if matches!(text.trim(), "/exit" | "/quit") {
        Some(InputEvent::Exit)
    } else {
        Some(InputEvent::Submit {
            display: text.clone(),
            text,
            pasted,
        })
    }
}

fn format_question_panel(
    question: &QuestionPromptView,
    selected_index: usize,
    custom_input: &str,
    checked: &BTreeSet<usize>,
) -> String {
    let mut lines = Vec::new();
    let theme = crate::render::theme();
    let support = crate::render::ColorSupport::detect();
    let caption = ChoiceText::new(theme, support, false);
    lines.push(format!(
        "{}{}",
        caption.muted(&format!(
            "{}/{}  ",
            question.index + 1,
            question.total.max(1)
        )),
        question.prompt
    ));
    for (index, option) in question.options.iter().enumerate() {
        let selector = if index == selected_index { ">" } else { " " };
        let choice = ChoiceText::new(theme, support, index == selected_index);
        let marker = if option.recommended {
            " (recommended)"
        } else {
            ""
        };
        let description = option
            .description
            .as_deref()
            .filter(|description| !description.is_empty())
            .map_or(String::new(), |description| format!(" - {description}"));
        let mark = if question.multi_select {
            choice_mark(checked.contains(&index))
        } else {
            ""
        };
        lines.push(format!(
            "{}{}{}",
            choice.prefix(&format!("{selector} [{}] {mark}", index + 1)),
            choice.body(&option.label),
            choice.muted(&format!("{marker}{description}")),
        ));
    }
    let max_digit = question.options.len().min(9);
    // Built-in custom-input row: every DialPad has it. When the question opted
    // into free text (`allow_custom_input`), it accepts typing in-place; the row
    // shows the typed buffer (with a caret when selected) or the hint. When the
    // question did not opt in, the row is omitted.
    if question.allow_custom_input {
        let on_row = selected_index == question.options.len();
        let choice = ChoiceText::new(theme, support, on_row);
        let selector = if on_row { ">" } else { " " };
        let body = if custom_input.is_empty() {
            let hint = question
                .custom_input_hint
                .as_deref()
                .filter(|hint| !hint.is_empty())
                .unwrap_or("type your own answer");
            if on_row {
                // Show a caret so it reads as an active field once selected.
                format!("{}{}", choice.body("\u{2588} "), choice.muted(hint))
            } else {
                choice.muted(hint)
            }
        } else if on_row {
            choice.body(&format!("{custom_input}\u{2588}"))
        } else {
            choice.body(custom_input)
        };
        lines.push(format!(
            "{}{body}",
            choice.prefix(&format!("{selector} [+] "))
        ));
    }
    if let Some(row) = question.submit_row() {
        lines.push(submit_row_line(
            support,
            selected_index == row,
            checked.len(),
        ));
    }
    let arrow_hint = if question.back_value.is_none() {
        ""
    } else if question.options.iter().any(|o| o.is_navigable) {
        "\u{2190}\u{2192} back/open \u{00b7} "
    } else {
        "\u{2190} back \u{00b7} "
    };
    let custom_hint = if question.allow_custom_input {
        " \u{00b7} type to enter your own"
    } else {
        ""
    };
    let digit_hint = if question.multi_select {
        let digits = if max_digit >= 2 {
            format!("/1-{max_digit}")
        } else {
            String::new()
        };
        format!(" \u{00b7} Enter/Space{digits} choose")
    } else if max_digit >= 2 {
        format!(" \u{00b7} 1-{max_digit} quick select")
    } else {
        String::new()
    };
    let enter_hint = if question.multi_select {
        "[Submit] sends"
    } else {
        "Enter confirm"
    };
    lines.push(caption.muted(&format!(
        "  {arrow_hint}\u{2191}\u{2193} navigate{digit_hint}{custom_hint} \u{00b7} {enter_hint}",
    )));
    lines.join("\n")
}

/// The row that sends a multi-select answer, with how many options it holds.
fn submit_row_line(support: crate::render::ColorSupport, on_row: bool, chosen: usize) -> String {
    let choice = ChoiceText::new(crate::render::theme(), support, on_row);
    let selector = if on_row { ">" } else { " " };
    format!(
        "{}{}{}",
        choice.prefix(&format!("{selector} ")),
        choice.body("[Submit]"),
        choice.muted(&format!(" ({chosen} chosen)")),
    )
}

/// Message type for the output channel: distinguishes complete lines
/// (which need a trailing newline) from raw byte chunks (which already
/// include their own newlines from the markdown renderer).
enum OutputMsg {
    /// User echo formatted identically for live output and session replay.
    UserPrompt(runtime::turn_input::InputEcho),
    /// One event's stable history and replacement live prose, in order.
    TranscriptUpdate {
        committed: Vec<HistoryPart>,
        preview: PreviewUpdate,
    },
    /// An independent message, such as a slash command report or notice.
    Block(String),
    /// Raw chunk — `StdoutHandle::print`, no extra newline.
    Raw(String),
    /// Replace the transient tool summary without committing it to history.
    ToolProgress(Option<String>),
    /// A barrier: flush preceding output before releasing terminal ownership.
    Suspend(TerminalHandoff),
}

struct TerminalHandoff {
    ready: SyncSender<io::Result<()>>,
    resume: Receiver<()>,
    done: SyncSender<io::Result<()>>,
}

/// Restores the render loop even when the external operation errors or unwinds.
pub struct TerminalSuspension {
    resume: Option<SyncSender<()>>,
    done: Receiver<io::Result<()>>,
}

impl TerminalSuspension {
    pub fn finish(&mut self) -> io::Result<()> {
        if let Some(resume) = self.resume.take() {
            let _ = resume.send(());
            return self
                .done
                .recv()
                .map_err(|_| io::Error::other("terminal render loop stopped"))?;
        }
        Ok(())
    }
}

impl Drop for TerminalSuspension {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Default lifetime of the "Press Ctrl-C again to exit" footer hint.
const CTRLC_HINT_TTL: Duration = Duration::from_secs(3);

/// How long that hint stays in the footer.
///
/// Overridable through `SUDOCODE_CTRLC_HINT_TTL_MS` because the hint is a
/// short-lived transient and a PTY test can only observe it by polling the
/// rendered screen. At three seconds a loaded machine can stall a 50ms poll
/// past the deadline, and the hint is then gone for good — the test spins out
/// its whole budget and fails, having tested the scheduler rather than the
/// footer. Handing the test a TTL makes both directions deterministic: a long
/// one to assert *where* the hint renders, a short one to assert that it
/// clears.
///
/// Read per use rather than cached: tests set it per-process before the REPL
/// starts, and a `OnceLock` would freeze whichever value happened to be first.
fn ctrlc_hint_ttl() -> Duration {
    std::env::var("SUDOCODE_CTRLC_HINT_TTL_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map_or(CTRLC_HINT_TTL, Duration::from_millis)
}

/// Channel-backed output handle for routing text from the runner thread
/// to the iocraft render loop. Clone is cheap. Implements `std::io::Write`
/// so it can be used as a stdout replacement.
#[derive(Clone)]
pub struct OutputSender {
    tx: smol::channel::Sender<OutputMsg>,
}

// The loop sleeps on this channel's receiver, so a message wakes it.
impl SharedWithLoop for OutputSender {}

impl OutputSender {
    pub(crate) fn user_prompt(&self, input: runtime::turn_input::InputEcho) {
        let _ = self.tx.send_blocking(OutputMsg::UserPrompt(input));
    }
    pub(crate) fn tool_progress(&self, text: Option<String>) {
        let _ = self.tx.send_blocking(OutputMsg::ToolProgress(text));
    }

    pub(crate) fn transcript_update(&self, committed: Vec<HistoryPart>, preview: PreviewUpdate) {
        let _ = self
            .tx
            .send_blocking(OutputMsg::TranscriptUpdate { committed, preview });
    }

    pub fn println(&self, text: &str) {
        let _ = self.tx.send_blocking(OutputMsg::Block(text.to_string()));
    }

    pub fn suspend(&self) -> io::Result<TerminalSuspension> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        self.tx
            .send_blocking(OutputMsg::Suspend(TerminalHandoff {
                ready: ready_tx,
                resume: resume_rx,
                done: done_tx,
            }))
            .map_err(|_| io::Error::other("terminal render loop stopped"))?;
        ready_rx
            .recv()
            .map_err(|_| io::Error::other("terminal handoff failed"))??;
        Ok(TerminalSuspension {
            resume: Some(resume_tx),
            done: done_rx,
        })
    }
}

impl Write for OutputSender {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf).to_string();
        let _ = self.tx.send_blocking(OutputMsg::Raw(text));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The cache-TTL footer tip, the advice behind it, and whether the tip offers
/// a switch (a footer stop that opens the TTL panel).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CacheTip {
    pub tip: Option<engine_core::Tip>,
    pub advice: Option<engine_core::cache_advisor::TtlAdvice>,
    pub actionable: bool,
}

/// Events from the iocraft UI to the coordinator thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InteractionFocus {
    pub id: String,
    pub revision: u64,
    pub index: usize,
}

/// Events from the iocraft UI to the coordinator thread.
#[derive(Debug, PartialEq, Eq)]
pub enum InputEvent {
    RefreshAgents,
    /// A submitted line. `text` is the full content (paste placeholders
    /// expanded) sent to the model; `display` is the compact echo form (paste
    /// collapsed). The coordinator — not the UI — writes the `❯ display` echo to
    /// scrollback, so it can defer it when the input is queued behind a turn.
    Submit {
        text: String,
        display: String,
        /// Byte ranges of `display` that were pasted.
        pasted: Vec<std::ops::Range<usize>>,
    },
    Queue {
        text: String,
        display: String,
        pasted: Vec<std::ops::Range<usize>>,
    },
    /// An option value, literal custom text, or QUESTION_BACK. The input view
    /// already resolves digit shortcuts; consumers must preserve this value.
    QuestionAnswer {
        question_id: Option<u64>,
        text: String,
    },
    OpenInteractions(Option<InteractionFocus>),
    DismissInteraction,
    InteractionAnswer {
        focus: InteractionFocus,
        answer: String,
    },
    /// A question the turn asks took the slot from a REPL picker, or arrived
    /// first and turned one away: the picker is no longer on screen. Sent in
    /// screen order with answers, so an answer before it was for the picker.
    QuestionSuperseded,
    /// Inspect the frozen review without answering it.
    InspectDocument(String),
    InspectTools,
    BackgroundTask(engine_events::BackgroundTaskAction),
    /// A prompt-cache TTL chosen in the TTL panel.
    SetCacheTtl {
        choice: engine_core::cache_ttl::TtlChoice,
        force_now: bool,
    },
    /// Esc: the coordinator flushes pending input, interrupts for a held
    /// message, or cancels when none is pending.
    Abort,
    /// Ctrl+C always cancels, even with pending input.
    Cancel,
    Exit,
}

fn review_shortcut(code: KeyCode, modifiers: KeyModifiers, slot: &AttentionSlot) -> bool {
    (code == KeyCode::Char('q') && modifiers == KeyModifiers::ALT)
        || (code == KeyCode::Left
            && modifiers == KeyModifiers::SHIFT
            && matches!(
                slot,
                AttentionSlot::Preview { .. } | AttentionSlot::Reviewing { .. }
            ))
}

/// The footer's keys while a turn runs.
#[must_use]
#[inline]
pub(crate) const fn running_input_controls(action: EscapeAction) -> &'static str {
    match action {
        EscapeAction::Interrupt => {
            "Esc interrupt and send · Ctrl+C cancel · Enter steer · Tab queue"
        }
        EscapeAction::Flush => "Esc flush · Ctrl+C cancel · Enter steer · Tab queue",
        EscapeAction::Cancel => "Esc/Ctrl+C cancel · Enter steer · Tab queue",
    }
}

shared_with_loop! {
    /// Handle returned by `spawn_repl_ui` for the coordinator to use.
    ///
    /// This is everything of the UI that another thread holds.
    pub struct ReplHandle {
        pub output: OutputSender,
        pub ui: UiCommandSender,
        pub input_rx: Receiver<InputEvent>,
        pub spinner: ActivityState,
        ui_thread: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    }
}

impl ReplHandle {
    /// Decompose into parts for the coordinator event channel bridge.
    /// The returned join closure replaces `self.join()` — call it after
    /// the coordinator loop exits. It returns why the UI stopped by itself,
    /// if it did.
    #[allow(clippy::type_complexity)]
    pub fn split(
        self,
    ) -> (
        OutputSender,
        UiCommandSender,
        Receiver<InputEvent>,
        ActivityState,
        Box<dyn FnOnce() -> std::io::Result<()>>,
    ) {
        let join_fn = {
            let ui_thread = self.ui_thread;
            Box::new(move || {
                if let Some(h) = ui_thread {
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_millis(300);
                    while !h.is_finished() {
                        if std::time::Instant::now() >= deadline {
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    return h.join().unwrap_or_else(|panic| {
                        let reason = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("unknown panic");
                        Err(std::io::Error::other(reason.to_string()))
                    });
                }
                Ok(())
            }) as Box<dyn FnOnce() -> std::io::Result<()>>
        };
        (self.output, self.ui, self.input_rx, self.spinner, join_fn)
    }
}

// ── PendingSlot — in-flight tools and queued messages ─────────────────

/// One pending item awaiting the user's eye at a turn boundary: either an
/// in-flight tool call (rendered as a running L-frame card) or a message queued
/// for the next turn (a human `❯` line or an inbound `Message from …` line). They share
/// one ordered list so the overlay shows exactly what arrived, in arrival order
/// — a tool starting, then a peer message, then another tool, interleave the
/// way they happened rather than being grouped into two panes.
#[derive(Clone, Debug)]
pub enum PendingItem {
    /// An in-flight tool call. Keyed by `tool_use_id`; removed on completion
    /// (the finished green/red card is written to scrollback by the render
    /// engine, not here).
    Tool(ToolCard),
    /// A message queued for the next turn — `display` is the compact one-line
    /// form (`❯ …` for human, `Message from sender: …` for a peer). Purely transient:
    /// the coordinator echoes the real line to scrollback when it flushes.
    /// `is_human` distinguishes a typed input from an inbound A2A/peer message
    /// so the empty-buffer `↑` removes all human chips (matching the
    /// coordinator's `dequeue_all_human`) while leaving peer chips in place.
    Input {
        id: u64,
        display: String,
        is_human: bool,
        delivery: engine_events::InputDelivery,
    },
}

/// Half of a running card's frame pulse, so one breath takes about a second:
/// slow enough to read as breathing rather than blinking.
const PULSE_HALF_PERIOD_MS: u128 = 480;

/// Whether running cards' frames are at the quiet point of their pulse now.
/// Wall-clock based, so event-driven redraws never speed it up. The 80 ms
/// Running tick samples it, and the canvas diff writes only the frame cells
/// that changed colour.
fn is_pulse_low_now() -> bool {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|now| now.as_millis() / PULSE_HALF_PERIOD_MS % 2 == 1)
}

/// Render the pending overlay: in-flight tool cards and queued messages in one
/// ordered list, joined into one multi-line string. `is_pulse_low` is the
/// running cards' frame pulse phase.
///
/// Queued messages take priority in the height budget — they are the thing the
/// user is waiting to see (a queued input, an inbound A2A), and each is one
/// line, so all of them always render, in arrival order. Tool cards fill the
/// remaining budget in arrival order; excess tool cards collapse to a
/// `… +N more tools` line so a busy turn can't push a message out of view.
///
/// A pure projection of `items` — it never commits to scrollback (the render
/// engine commits finished tool cards; the coordinator echoes flushed messages).
/// The layout owner budgets the resulting projection alongside all other slots.
/// `max_lines` bounds full tool cards, not the terminal height.
fn render_pending_overlay(
    items: &[PendingItem],
    max_lines: usize,
    term_width: usize,
    is_pulse_low: bool,
) -> String {
    use crate::render::{DIM, RESET};

    if items.is_empty() {
        return String::new();
    }
    let support = crate::render::ColorSupport::detect();
    let theme = crate::render::theme();
    // Messages are one line each and always shown; reserve their space first so
    // tool cards (multi-line) can never crowd a queued message out.
    let message_count = items
        .iter()
        .filter(|i| matches!(i, PendingItem::Input { .. }))
        .count();
    // Budget left for tool-card lines after messages take their rows. Keep at
    // least room for the overflow marker if there are any tools.
    let tool_budget = max_lines.saturating_sub(message_count);

    let cards: Vec<_> = items
        .iter()
        .map(|item| match item {
            PendingItem::Tool(card) => Some(
                crate::cli::format::render_tool_card_with_width(
                    &card.content,
                    card.status,
                    term_width,
                    is_pulse_low,
                )
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>(),
            ),
            PendingItem::Input { .. } => None,
        })
        .collect();
    let tool_lines: usize = cards.iter().flatten().map(Vec::len).sum();
    let tools_total = cards.iter().flatten().count();
    // Reserve the marker only when something really overflows. Five compact
    // two-line cards fit in ten rows; reserving unconditionally hid the fifth.
    let visible_budget = tool_budget.saturating_sub(usize::from(tool_lines > tool_budget));
    let mut lines = Vec::new();
    let mut tool_lines_used = 0;
    let mut tools_shown = 0;
    for (item, card_lines) in items.iter().zip(cards) {
        match item {
            PendingItem::Input {
                display, delivery, ..
            } => {
                lines.push(queued_message::render(
                    display,
                    *delivery == engine_events::InputDelivery::Steer,
                    term_width,
                    support,
                    *theme,
                ));
            }
            PendingItem::Tool(_) => {
                let card_lines = card_lines.expect("tool card projection");
                if tool_lines_used + card_lines.len() <= visible_budget {
                    tool_lines_used += card_lines.len();
                    lines.extend(card_lines);
                    tools_shown += 1;
                }
            }
        }
    }
    let tools_hidden = tools_total - tools_shown;
    if tools_hidden > 0 {
        lines.push(crate::render::text_layout::truncate_to_width(
            &format!("{DIM}… +{tools_hidden} more tools{RESET}"),
            term_width,
        ));
    }
    lines.join("\n")
}

held_by_loop! {
    /// Context passed to `ReplApp` via `ContextProvider`: everything the loop
    /// reads. The loop sleeps while idle, so a field that another thread
    /// could write unseen does not compile. `render/wake.rs` lists the kinds
    /// a field can be.
    struct ReplContext {
        tasks: Local<TaskBrowser>,
        prose_preview: Local<ProsePreview>,
        initial_history: LayoutPolicy,
        output_rx: smol::channel::Receiver<OutputMsg>,
        terminal_handoff: Local<Option<TerminalHandoff>>,
        ui_rx: Local<Receiver<UiCommand>>,
        /// Each frame notifies the loop with this, for the deadlines the frame
        /// can move. No other thread holds it: what `ReplHandle` gives them wakes
        /// the loop as part of each write.
        wake: Wake,
        wake_listener: WakeListener,
        input_tx: SyncSender<InputEvent>,
        spinner: ActivityState,
        permission_mode: String,
        stderr_redir: Local<Option<stderr_redirect::StderrRedirect>>,
        /// Todo items for the `TodoSlot`. Updated by `UiCommand::UpdateTodos`
        /// in the UI loop, read during the render phase. Uses `Arc<Mutex>`
        /// instead of a `use_state` hook to avoid shifting hook indices.
        todo_items: Local<Vec<runtime::Todo>>,
        /// Running tool cards for the StagingSlot overlay, in insertion order.
        /// Pending items for the overlay above the StatusSlot: in-flight tool cards
        /// and queued messages (human + inbound A2A) in one ordered list, so the
        /// overlay shows arrival order across both. `ToolStarted`/`InputUpsert`
        /// append; `ToolFinished` removes a tool by id; `InputsClear` drops
        /// the queued messages. Same `Arc<Mutex>` rationale as `todo_items` —
        /// avoids shifting hook indices.
        pending: Local<Vec<PendingItem>>,
        /// Earlier prompts `↑` walks before anything typed in this process.
        input_history: Arc<Vec<String>>,
        /// Runtime values Tab offers for slash-command arguments (models, session
        /// ids, the working directory). The coordinator refreshes it between turns,
        /// so a key press only filters what is already here.
        completions: ReadOnInput<Mutex<commands::CompletionContext>>,
        /// The status line a resumed session opens with. Part of the first frame,
        /// not a later command, so the editor never accepts input without it.
        initial_turn_result: Option<(u32, Arc<StyledText>)>,
        /// Empty-buffer `↑` asks the engine for editable queued human text.
        /// Peer input and messages with attachments stay queued. With no
        /// recalled text the editor walks prompt history.
        dequeue_hook: Option<ReadOnInput<DequeueFn>>,
    }
}

// Values the context is given before the loop starts. Nothing writes them
// afterwards.
impl HeldByLoop for LayoutPolicy {}
impl HeldByLoop for String {}
impl HeldByLoop for Arc<Vec<String>> {}
impl HeldByLoop for (u32, Arc<StyledText>) {}

/// Empty-buffer `↑` dequeue hook — see [`ReplContext::dequeue_hook`].
pub type UpArrowDequeueHook = Arc<DequeueFn>;
type DequeueFn = dyn Fn() -> Option<String> + Send + Sync;

#[component]
fn ReplApp(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let ctx = hooks.use_context::<ReplContext>();
    let prose_preview = ctx.prose_preview.clone();
    let prose_preview_for_future = ctx.prose_preview.clone();
    let initial_history = ctx.initial_history;
    let output_rx = ctx.output_rx.clone();
    let terminal_handoff = Arc::clone(&ctx.terminal_handoff);
    let terminal_handoff_for_future = Arc::clone(&ctx.terminal_handoff);
    let ui_rx = Arc::clone(&ctx.ui_rx);
    let wake = ctx.wake.clone();
    let wake_listener = ctx.wake_listener.clone();
    let input_tx = ctx.input_tx.clone();
    let spinner = ctx.spinner.clone();
    let permission_mode = ctx.permission_mode.clone();
    let stderr_redir = Arc::clone(&ctx.stderr_redir);
    let todo_items = Arc::clone(&ctx.todo_items);
    let initial_turn_result = ctx.initial_turn_result.clone();
    let todo_items_for_future = Arc::clone(&ctx.todo_items);
    let pending = Arc::clone(&ctx.pending);
    let pending_for_future = Arc::clone(&ctx.pending);
    let dequeue_hook = ctx.dequeue_hook.clone();
    let input_history = Arc::clone(&ctx.input_history);
    let completions = ctx.completions.clone();
    let tasks = Arc::clone(&ctx.tasks);
    let tasks_for_future = Arc::clone(&ctx.tasks);
    let tasks_for_events = Arc::clone(&ctx.tasks);
    drop(ctx);

    // use_terminal_size must be called before use_future and use_terminal_events
    // to maintain consistent hook ordering.
    let (term_width, term_height) = hooks.use_terminal_size();
    let input_frame = hooks.use_input_frame();
    let editor_frame = hooks.use_input_frame();
    let input_trace = hooks.use_memo(
        || input_trace::InputTrace::open().map(|trace| Arc::new(Mutex::new(trace))),
        (),
    );

    let (stdout, _stderr) = hooks.use_output();
    let system = hooks.use_context::<SystemContext>().clone();
    // The render loop runs the work once this frame is presented, with the
    // terminal released. If it can't be released, the work is dropped and
    // the closed channels tell the requester.
    let hand_off_terminal = hooks.use_async_handler({
        let system = system.clone();
        let stderr_redir = Arc::clone(&stderr_redir);
        move |request: TerminalHandoff| {
            let system = system.clone();
            let stderr_redir = Arc::clone(&stderr_redir);
            async move {
                let _ = system
                    .suspend(async move {
                        let mut redir =
                            stderr_redir.lock().expect("stderr redirect mutex poisoned");
                        let released = redir
                            .as_mut()
                            .map_or(Ok(()), stderr_redirect::StderrRedirect::suspend);
                        let is_released = released.is_ok();
                        if request.ready.send(released).is_ok() && is_released {
                            // Channel closure also releases us if the caller unwinds.
                            let _ = request.resume.recv();
                        }
                        let restored = redir
                            .as_mut()
                            .map_or(Ok(()), stderr_redirect::StderrRedirect::resume);
                        let _ = request.done.send(restored);
                    })
                    .await;
            }
        }
    });
    let mut input_value = hooks.use_state(String::new);
    let mut frame = hooks.use_state(|| 0usize);
    let mut background_frame = hooks.use_state(|| 0usize);
    let mut background_animation = hooks.use_ref_default::<bool>();
    let mut foreground_state = hooks.use_state(|| EngineState::Idle);
    let mut tool_progress = hooks.use_state(|| None::<String>);
    let mut turn_result = hooks.use_state(move || initial_turn_result);
    let mut has_submitted = hooks.use_state(|| false);
    let mut input_slot = hooks.use_state(|| InputSlot::TextInput);
    let mut focused_interaction = hooks.use_state(|| None::<InteractionFocus>);
    let mut reviews = hooks.use_state(AttentionSlot::default);
    let mut question_owner = hooks.use_state(|| QuestionOwner::Repl);
    let mut should_exit = hooks.use_state(|| false);
    let mut last_ctrlc = hooks.use_state(|| None::<Instant>);
    let mut prompt_history = hooks.use_state(|| input_history.to_vec());
    let mut active_permission_mode = hooks.use_state(|| permission_mode);
    let mut history_cursor = hooks.use_state(|| None::<usize>);
    let saved_input = hooks.use_state(String::new);
    let mut tab_candidates = hooks.use_state(Vec::<String>::new);
    let mut tab_index = hooks.use_state(|| 0usize);
    let mut footer_hint = hooks.use_state(|| None::<(String, Instant)>);
    let mut footer_tips = hooks.use_state(FooterTips::default);
    let mut escape = hooks.use_state(EscapeAction::default);
    let mut dialpad_cursor = hooks.use_state(|| 0usize);
    // Free-text buffer for a DialPad's built-in custom-input row. Every DialPad
    // has this row (empty until the question opts in via `allow_custom_input`);
    // typing appends here in-place — no slot switch, no component-mount race —
    // mirroring how FuzzySelect owns its `filter`. Cleared when a question opens.
    let mut dialpad_input = hooks.use_state(String::new);
    // Options chosen so far in a multi-select DialPad; reset when a question opens.
    let mut dialpad_checked = hooks.use_state(BTreeSet::<usize>::new);
    // Ephemeral paste store: placeholder_id -> real pasted text.
    // Allocated when the user pastes, freed on submit/clear.
    // Never persisted — the real content goes into the submitted message.
    let mut paste_store = hooks.use_state(std::collections::HashMap::<u32, String>::new);
    let mut next_paste_id = hooks.use_state(|| 1u32);
    let mut input_reviewable = hooks.use_state(|| true);
    let mut measurements = hooks.use_ref_default::<Measurements>();

    // TextInput drains its keys before the parent hook. Send Ctrl+C from
    // the same consumer as Enter so a single read cannot invert their order.
    // The parent still owns cancellation when the editor cannot take input.
    let mut interrupt = move |tx: &SyncSender<InputEvent>| {
        let now = Instant::now();
        if last_ctrlc
            .get()
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(800))
        {
            let _ = tx.send(InputEvent::Exit);
            should_exit.set(true);
        } else {
            last_ctrlc.set(Some(now));
            let _ = tx.send(InputEvent::Cancel);
            let hint = format!(
                "{}Press Ctrl-C again to exit{}",
                crate::render::DIM,
                crate::render::RESET
            );
            footer_hint.set(Some((hint, now + ctrlc_hint_ttl())));
        }
    };

    // Drain keys against their current UI owner before applying asynchronous
    // panel changes. Otherwise the editor's /ps submission Enter can also enter
    // task details when OpenTasks is applied between the two event consumers.
    // Clone for the terminal event handler.
    let input_tx_for_events = input_tx.clone();
    let _stdout_for_events = stdout.clone();

    hooks.use_terminal_events({
        let input_frame = input_frame.clone();
        let editor_frame = editor_frame.clone();
        let record_input = move |input, frame_current| {
            if let Some(trace) = &input_trace {
                trace.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record(
                    input,
                    (term_width, term_height),
                    input_reviewable.get(),
                    frame_current,
                );
            }
        };
        move |event| match event {
            TerminalEvent::Key(KeyEvent {
                code,
                kind,
                modifiers,
                ..
            }) if kind != KeyEventKind::Release => {
                let frame_current = input_frame.is_current();
                record_input(input_trace::ObservedInput::Key(code), frame_current);
                let current_slot = input_slot.read().clone();
                let interaction = focused_interaction.read().clone();
                if review_shortcut(code, modifiers, &reviews.read())
                    && (matches!(current_slot, InputSlot::TextInput) || interaction.is_some())
                    && tasks_for_events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).focus == TaskFocus::Input {
                    // Cycling must never silently discard an unfinished answer.
                    // Esc is the explicit way to abandon one and return to chat.
                    let editing = match &current_slot {
                        InputSlot::TextInput => false,
                        InputSlot::DialPad(q) => q.index > 0 || q.initial_value.is_some()
                            || !dialpad_input.read().is_empty() || !dialpad_checked.read().is_empty(),
                        InputSlot::FuzzySelect(fs) => fs.question.index > 0 || fs.question.initial_value.is_some()
                            || !fs.filter.is_empty() || !fs.checked.is_empty(),
                    };
                    if editing {
                        footer_hint.set(Some(("Finish the answer or press Esc to discard it".into(), Instant::now() + Duration::from_secs(3))));
                    } else if kind == KeyEventKind::Press {
                        let _ = input_tx_for_events.send(InputEvent::OpenInteractions(interaction));
                    }
                    return;
                }
                if code == KeyCode::Esc && interaction.is_some() {
                    focused_interaction.set(None);
                    input_slot.set(InputSlot::TextInput);
                    let _ = input_tx_for_events.send(InputEvent::DismissInteraction);
                    return;
                }
                if code == KeyCode::Char('o') && modifiers.contains(KeyModifiers::CONTROL) {
                    if matches!(current_slot, InputSlot::TextInput)
                        && tasks_for_events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).focus == TaskFocus::Input {
                        if kind == KeyEventKind::Press {
                            let _ = input_tx_for_events.send(InputEvent::InspectTools);
                        }
                        return;
                    }
                    let question = match &current_slot {
                        InputSlot::DialPad(question) => Some(question),
                        InputSlot::FuzzySelect(state) => Some(&state.question),
                        InputSlot::TextInput => None,
                    };
                    if let Some(question) = question.filter(|q| q.description.is_some()) {
                        let document = prompt_text::render_document(
                            question.description.as_ref().expect("description checked"),
                            &question.presentation,
                            crate::render::query_terminal_width(),
                        );
                        let _ = input_tx_for_events.send(InputEvent::InspectDocument(document));
                        return;
                    }
                }
                // Never submit or edit contents that cannot be reviewed. The
                // mounted editor preserves its buffer/cursor while unfocused.
                if !(code == KeyCode::Esc
                    || input_reviewable.get() && frame_current
                    || code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL))
                {
                    return;
                }
                // One keyboard owner. Task browsing never sends a model prompt
                // or cancels the parent turn, and questions retain priority.
                if matches!(current_slot, InputSlot::TextInput) {
                    let mut browser = tasks_for_events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let focus = browser.focus;
                    let is_cancel = code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL);
                    if focus != TaskFocus::Input && is_cancel {
                        browser.close();
                        input_value.set(String::new());
                    }
                    // Navigation is local; cancellation always reaches the
                    // same handler below, including double Ctrl+C to exit.
                    if focus != TaskFocus::Input && !is_cancel {
                        let previous_tab = browser.tab;
                        match (focus, code) {
                            (TaskFocus::List | TaskFocus::Detail, _) if browser.tab == tasks::TaskTab::Peers => {
                                if browser.peer_key(code) {
                                    let _ = input_tx_for_events.send(InputEvent::RefreshAgents);
                                }
                            }
                            (TaskFocus::List | TaskFocus::Detail, _) if browser.tab == tasks::TaskTab::Scheduled => {
                                browser.scheduled_key(code);
                            }
                            (TaskFocus::List, KeyCode::Left | KeyCode::Right) => browser.switch_tab(code == KeyCode::Right),
                            (TaskFocus::Footer, KeyCode::Enter | KeyCode::Down) => browser.open(),
                            (TaskFocus::Footer, KeyCode::Esc | KeyCode::Up) => browser.close(),
                            (TaskFocus::List, KeyCode::Down) => browser.move_selection(true),
                            (TaskFocus::List, KeyCode::Up) => browser.move_selection(false),
                            (TaskFocus::List, KeyCode::Enter) => {
                                if let Some(id) = browser.detail() {
                                    let _ = input_tx_for_events.send(InputEvent::BackgroundTask(engine_events::BackgroundTaskAction::Inspect { id }));
                                }
                            }
                            (TaskFocus::List, KeyCode::Esc) => browser.close(),
                            (TaskFocus::Detail, KeyCode::Esc) if modifiers.contains(KeyModifiers::ALT) => browser.close(),
                            (TaskFocus::Detail, KeyCode::Esc) => browser.open(),
                            (TaskFocus::Detail, KeyCode::Up | KeyCode::PageUp) => browser.scroll(true, if code == KeyCode::PageUp { 10 } else { 1 }),
                            (TaskFocus::Detail, KeyCode::Down | KeyCode::PageDown) => browser.scroll(false, if code == KeyCode::PageDown { 10 } else { 1 }),
                            (TaskFocus::List | TaskFocus::Detail, KeyCode::Char('k')) => {
                                if let Some(id) = browser.stop_id() { let _ = input_tx_for_events.send(InputEvent::BackgroundTask(engine_events::BackgroundTaskAction::Stop { id })); }
                            }
                            (TaskFocus::Footer, KeyCode::Char(_)) if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                                browser.close();
                            }
                            (TaskFocus::Footer | TaskFocus::Tip, KeyCode::Left | KeyCode::Right) => {
                                browser.move_footer_stop(code == KeyCode::Right);
                            }
                            (TaskFocus::Tip, KeyCode::Enter | KeyCode::Down) => browser.open_ttl(),
                            (TaskFocus::Tip, KeyCode::Esc | KeyCode::Up) => browser.close(),
                            (TaskFocus::Tip, KeyCode::Char(_)) if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                                browser.close();
                            }
                            (TaskFocus::Ttl, KeyCode::Up | KeyCode::Down) => browser.move_ttl(code == KeyCode::Down),
                            (TaskFocus::Ttl, KeyCode::Esc) => browser.close_ttl(),
                            (TaskFocus::Ttl, KeyCode::Enter | KeyCode::Char('n')) => {
                                let _ = input_tx_for_events.send(InputEvent::SetCacheTtl {
                                    choice: browser.ttl_choice(),
                                    force_now: code == KeyCode::Char('n'),
                                });
                                browser.close();
                            }
                            _ => {}
                        }
                        if browser.tab == tasks::TaskTab::Peers && previous_tab != browser.tab {
                            let _ = input_tx_for_events.send(InputEvent::RefreshAgents);
                        }
                        frame.set(frame.get().wrapping_add(1));
                        return;
                    }
                    if code == KeyCode::Left && modifiers.is_empty() && input_value.read().is_empty() {
                        browser.open_agents();
                        let _ = input_tx_for_events.send(InputEvent::RefreshAgents);
                        frame.set(frame.get().wrapping_add(1));
                        return;
                    }
                    if code == KeyCode::Down && browser.has_footer_stop() && history_cursor.get().is_none()
                        && input_value.read().is_empty() {
                        browser.focus_footer();
                        frame.set(frame.get().wrapping_add(1));
                        return;
                    }
                }
                match code {
                    // ── Enter ──────────────────────────────────────────
                    KeyCode::Enter if !modifiers.contains(KeyModifiers::SHIFT) => {
                        match &current_slot {
                            InputSlot::DialPad(question) => {
                                let selected = dialpad_cursor.get();
                                // Expand any paste placeholders so a collapsed
                                // paste is sent in full (same as TextInput
                                // submit).
                                let raw = dialpad_input.read().clone();
                                let store_snap = paste_store.read().clone();
                                let typed =
                                    expand_paste_placeholders(&raw, &store_snap).0.trim().to_string();
                                if question.multi_select || Some(selected) == question.custom_row() {
                                    let answer = if question.multi_select {
                                        // Enter chooses; only the Submit row
                                        // sends.
                                        let enter = question.multi_select_enter(
                                            selected,
                                            &dialpad_checked.read(),
                                            &typed,
                                        );
                                        match enter {
                                            MultiSelectEnter::Toggle(index) => {
                                                toggle_choice(&mut dialpad_checked.write(), index);
                                                String::new()
                                            }
                                            MultiSelectEnter::GoTo(row) => {
                                                dialpad_cursor.set(row);
                                                String::new()
                                            }
                                            MultiSelectEnter::Send(answer) => answer,
                                            MultiSelectEnter::Stay => String::new(),
                                        }
                                    } else {
                                        // On the `[+]` row: the typed buffer is
                                        // the answer. An empty buffer does
                                        // nothing (stay on the row so the user
                                        // can type), matching an input field.
                                        typed
                                    };
                                    if !answer.is_empty() {
                                        if !*has_submitted.read() {
                                            has_submitted.set(true);
                                        }
                                        send_question_answer(&input_tx_for_events, answer, interaction.clone(), question.question_id);
                                        dialpad_input.set(String::new());
                                        if interaction.is_none() {
                                            paste_store.write().clear();
                                            next_paste_id.set(1);
                                            input_value.set(String::new());
                                            input_slot.set(InputSlot::TextInput);
                                        }
                                    }
                                } else {
                                    submit_dialpad_selection(question, selected, &input_tx_for_events, interaction.clone());
                                    if !*has_submitted.read() { has_submitted.set(true); }
                                    if interaction.is_none() {
                                        input_value.set(String::new());
                                        input_slot.set(InputSlot::TextInput);
                                    }
                                }
                            }
                            InputSlot::FuzzySelect(current) => {
                                // Prefer the highlighted option. If nothing
                                // matches the filter but the question allows
                                // custom input, submit the raw filter text as a
                                // free-form answer (e.g. a model name not in the
                                // list) instead of silently doing nothing.
                                // A multi-select list chooses the highlighted
                                // option instead, and sends from its Submit row.
                                let answer = {
                                    let mut slot = input_slot.write();
                                    if let InputSlot::FuzzySelect(fs) = &mut *slot {
                                        fs.enter()
                                    } else {
                                        None
                                    }
                                };
                                if let Some(answer) = answer {
                                    if !*has_submitted.read() { has_submitted.set(true); }
                                    send_question_answer(&input_tx_for_events, answer, interaction.clone(), current.question.question_id);
                                    if interaction.is_none() {
                                        if question_owner.get() != QuestionOwner::Inspector {
                                            input_value.set(String::new());
                                        }
                                        input_slot.set(InputSlot::TextInput);
                                    }
                                }
                            }
                            // TextInput owns submission and clearing at event
                            // time, before the next key can edit its buffer.
                            InputSlot::TextInput => {}
                        }
                    }
                    // ── Up/Down — DialPad option selection ─────────────
                    KeyCode::Up if matches!(current_slot, InputSlot::DialPad(ref q) if !q.options.is_empty()) => {
                        let cur = dialpad_cursor.get();
                        dialpad_cursor.set(cur.saturating_sub(1));
                    }
                    KeyCode::Down if matches!(current_slot, InputSlot::DialPad(ref q) if !q.options.is_empty()) => {
                        let cur = dialpad_cursor.get();
                        let max = match &current_slot {
                            // Below the options: the `[+]` row of a question
                            // that takes typed answers, then the Submit row of
                            // a multi-select one.
                            InputSlot::DialPad(q) => q.last_row(),
                            _ => 0,
                        };
                        dialpad_cursor.set((cur + 1).min(max));
                    }
                    // ── Up/Down — FuzzySelect cursor ───────────────────
                    KeyCode::Up if matches!(current_slot, InputSlot::FuzzySelect(_)) => {
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.move_up();
                        }
                    }
                    KeyCode::Down if matches!(current_slot, InputSlot::FuzzySelect(_)) => {
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.move_down();
                        }
                    }
                    // ── Left / Shift+Tab — submit back_value ───────────
                    KeyCode::Left | KeyCode::BackTab if matches!(current_slot, InputSlot::DialPad(_) | InputSlot::FuzzySelect(_)) => {
                        let back = match &current_slot {
                            InputSlot::DialPad(q) | InputSlot::FuzzySelect(FuzzySelectState { question: q, .. }) => {
                                q.back_value.clone().map(|value|(value,q.question_id))
                            }
                            InputSlot::TextInput => None,
                        };
                        if let Some((val,question_id)) = back {
                            send_question_answer(&input_tx_for_events, val, interaction.clone(), question_id);
                            if interaction.is_none() {
                                input_slot.set(InputSlot::TextInput);
                                input_value.set(String::new());
                            }
                        }
                    }
                    // ── Right — drill into navigable option ───────────
                    KeyCode::Right if matches!(current_slot, InputSlot::DialPad(_)) => {
                        if let InputSlot::DialPad(ref q) = current_slot {
                            let selected = dialpad_cursor.get();
                            if q.options.get(selected).is_some_and(|o| o.is_navigable) {
                                submit_dialpad_selection(q, selected, &input_tx_for_events, interaction.clone());
                                if interaction.is_none() {
                                    input_slot.set(InputSlot::TextInput);
                                    input_value.set(String::new());
                                }
                            }
                        }
                    }
                    KeyCode::Right if matches!(current_slot, InputSlot::FuzzySelect(_)) => {
                        let should_submit = {
                            let slot = input_slot.read();
                            if let InputSlot::FuzzySelect(ref fs) = *slot {
                                fs.selected_option().is_some_and(|o| o.is_navigable)
                            } else {
                                false
                            }
                        };
                        if should_submit {
                            let slot = input_slot.read();
                            if let InputSlot::FuzzySelect(ref fs) = *slot {
                                if let Some(option) = fs.selected_option() {
                                    send_question_answer(&input_tx_for_events, option.value.clone(), interaction.clone(), fs.question.question_id);
                                }
                            }
                            drop(slot);
                            if interaction.is_none() {
                                input_slot.set(InputSlot::TextInput);
                                input_value.set(String::new());
                            }
                        }
                    }
                    // ── Digit shortcut — DialPad only ─────────────────
                    // Only when NOT composing free text: an empty custom-input
                    // buffer AND the cursor not parked on the `[+]` row. Once you
                    // start typing (or select `[+]`), digits are literal input.
                    KeyCode::Char(ch)
                        if matches!(current_slot, InputSlot::DialPad(ref q)
                            if q.options.len() >= 2
                                && dialpad_input.read().is_empty()
                                && Some(dialpad_cursor.get()) != q.custom_row())
                            && ch.is_ascii_digit()
                            && !modifiers.contains(KeyModifiers::CONTROL)
                            && !modifiers.contains(KeyModifiers::ALT) =>
                    {
                        let digit = ch.to_digit(10).unwrap_or(0) as usize;
                        let option_count = match &current_slot {
                            InputSlot::DialPad(q) => q.options.len(),
                            _ => 0,
                        };
                        if digit >= 1 && digit <= option_count {
                            dialpad_cursor.set(digit - 1);
                            if matches!(current_slot, InputSlot::DialPad(ref q) if q.multi_select) {
                                toggle_choice(&mut dialpad_checked.write(), digit - 1);
                            } else if let InputSlot::DialPad(ref question) = current_slot {
                                submit_dialpad_selection(question, digit - 1, &input_tx_for_events, interaction.clone());
                                if !*has_submitted.read() { has_submitted.set(true); }
                                if interaction.is_none() {
                                    input_value.set(String::new());
                                    input_slot.set(InputSlot::TextInput);
                                }
                            }
                        }
                    }
                    // ── Space — choose an option in a multi-select question ──
                    // Only on an option row with nothing typed yet; once the
                    // `[+]` row has text, a space is part of that answer.
                    KeyCode::Char(' ')
                        if matches!(current_slot, InputSlot::DialPad(ref q)
                            if q.multi_select
                                && dialpad_input.read().is_empty()
                                && dialpad_cursor.get() < q.options.len())
                            && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        toggle_choice(&mut dialpad_checked.write(), dialpad_cursor.get());
                    }
                    KeyCode::Char(' ')
                        if matches!(current_slot, InputSlot::FuzzySelect(ref fs)
                            if fs.question.multi_select && !fs.filtered.is_empty())
                            && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.toggle();
                        }
                    }
                    // ── Typing a free-form answer — DialPad custom-input row ──
                    // A printable char (not a digit quick-select) appends to the
                    // DialPad's in-place custom-input buffer and moves the cursor
                    // onto the `[+]` row. No slot switch, so a fast keystroke
                    // burst can't be dropped by a component-mount race. Only when
                    // the question opted in via `allow_custom_input`.
                    KeyCode::Char(ch)
                        if matches!(current_slot, InputSlot::DialPad(ref q) if q.allow_custom_input)
                            && !modifiers.contains(KeyModifiers::CONTROL)
                            && !modifiers.contains(KeyModifiers::ALT) =>
                    {
                        if let InputSlot::DialPad(ref question) = current_slot {
                            let mut buf = dialpad_input.read().clone();
                            buf.push(ch);
                            dialpad_input.set(buf);
                            dialpad_cursor.set(question.options.len());
                        }
                    }
                    // ── Typing in FuzzySelect updates filter ──────────
                    KeyCode::Char(ch)
                        if matches!(current_slot, InputSlot::FuzzySelect(_))
                            && !modifiers.contains(KeyModifiers::CONTROL)
                            && !modifiers.contains(KeyModifiers::ALT) =>
                    {
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.filter.push(ch);
                            fs.apply_filter();
                        }
                    }
                    KeyCode::Backspace if matches!(current_slot, InputSlot::FuzzySelect(_)) => {
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.filter.pop();
                            fs.apply_filter();
                        }
                    }
                    KeyCode::Backspace
                        if matches!(current_slot, InputSlot::DialPad(_))
                            && !dialpad_input.read().is_empty() =>
                    {
                        let mut buf = dialpad_input.read().clone();
                        buf.pop();
                        dialpad_input.set(buf);
                    }
                    // ── Global keys ───────────────────────────────────
                    KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                        let _ = input_tx_for_events.send(InputEvent::Exit);
                        should_exit.set(true);
                    }
                    KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                        // TextInput applies this edit before the next queued key.
                        if !matches!(current_slot, InputSlot::TextInput) && question_owner.get() != QuestionOwner::Inspector {
                            input_value.set(String::new());
                            history_cursor.set(None);
                        }
                    }
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                        if !editor_frame.is_current() {
                            interrupt(&input_tx_for_events);
                        }
                        if !matches!(current_slot, InputSlot::TextInput) && question_owner.get() != QuestionOwner::Inspector {
                            input_value.set(String::new());
                            dialpad_input.set(String::new());
                        }
                    }
                    KeyCode::Esc => {
                        // The coordinator alone decides flush versus cancel;
                        // only cancellation sends ClearQuestion back to UI.
                        let _ = input_tx_for_events.send(InputEvent::Abort);
                    }
                    KeyCode::Tab
                        if matches!(current_slot, InputSlot::TextInput)
                            && !modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        let val = input_value.read().clone();
                        if val.starts_with('/') {
                            let candidates = tab_candidates.read().clone();
                            if candidates.len() > 1 && candidates.contains(&val) {
                                let idx = (tab_index.get() + 1) % candidates.len();
                                tab_index.set(idx);
                                input_value.set(candidates[idx].clone());
                            } else {
                                let suggestions = commands::complete_slash_input(
                                    &val,
                                    &completions
                                        .read(&OnInput::key(code))
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                                );
                                if !suggestions.is_empty() {
                                    input_value.set(suggestions[0].clone());
                                    tab_candidates.set(suggestions);
                                    tab_index.set(0);
                                }
                            }
                        }
                    }
                    _ => {
                        if code != KeyCode::Tab && !tab_candidates.read().is_empty() {
                            tab_candidates.set(Vec::new());
                        }
                    }
                }
            }
            // Bracketed paste. The iocraft `TextInput` component consumes this
            // via its own `on_paste` when the TextInput slot is active; for the
            // DialPad custom-input row (and FuzzySelect filter) that component is
            // not mounted, so route the paste into the active buffer here using
            // the SAME normalize/placeholder logic (DRY).
            TerminalEvent::BracketedPaste(pasted) => {
                let frame_current = input_frame.is_current();
                record_input(input_trace::ObservedInput::Paste, frame_current);
                if !input_reviewable.get() || !frame_current {
                    return;
                }
                let current_slot = input_slot.read().clone();
                match &current_slot {
                    InputSlot::DialPad(q)
                        if q.allow_custom_input
                            && dialpad_cursor.get() == q.options.len() =>
                    {
                        let current = dialpad_input.read().clone();
                        let mut id = next_paste_id.get();
                        let mut store = paste_store.write();
                        let new_val =
                            apply_paste_to_buffer(&current, &pasted, &mut id, &mut store);
                        drop(store);
                        next_paste_id.set(id);
                        dialpad_input.set(new_val);
                    }
                    InputSlot::FuzzySelect(_) => {
                        // FuzzySelect filters in place; a paste is just more
                        // filter text (short pastes only — a giant paste as a
                        // filter is nonsensical, so insert literally).
                        let mut slot = input_slot.write();
                        if let InputSlot::FuzzySelect(ref mut fs) = *slot {
                            fs.filter.push_str(&normalize_paste_newlines(&pasted));
                            fs.apply_filter();
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });

    // Clone handles for the future (StdoutHandle is Clone).
    let stdout_for_future = stdout.clone();
    let spinner_for_future = spinner.clone();
    let ui_rx_for_future = Arc::clone(&ui_rx);
    let stderr_redir_for_future = Arc::clone(&stderr_redir);
    let input_tx_for_future = input_tx.clone();

    // Each pass handles everything that is ready, then sleeps until something
    // arrives or the earliest deadline on screen is due. An idle prompt has no
    // deadline, so it runs no timer.
    hooks.use_future(async move {
        let mut todo_hide_deadline: Option<Instant> = None;
        let mut stderr_text = Utf8Stream::default();
        let mut history = initial_history;
        let mut task_clock_tick = Instant::now();
        let mut animation_due = Instant::now();
        let mut background_since: Option<Instant> = None;
        // The line a session starts with was written before any work.
        let mut turn_result_work = 0;
        let stderr_arrival = stderr_redir_for_future
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(stderr_redirect::StderrRedirect::arrival);
        let mut updates = Updates::new(output_rx.clone(), wake_listener, stderr_arrival);
        let mut deadline = None;
        loop {
            let output = updates.wait(deadline).await;
            let previous_history = history;
            let mut is_preview_changed = false;

            // Drain stderr redirect — route captured text through stdout
            // so it appears in the iocraft scrollback instead of corrupting
            // the canvas.
            // Arrival ends the sleep above until the pipe is empty again, so
            // every pass drains it.
            let captured = stderr_redir_for_future
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(stderr_redirect::StderrRedirect::drain);
            if let Some(captured) = captured {
                let text = stderr_text.push(&captured);
                history.observe_external(&text);
                write_iocraft_output(&stdout_for_future, &text, false);
            }

            // Coalesce queued output into one frame, with a bounded batch so
            // sustained output still gives terminal input a turn.
            let queued = std::iter::from_fn(|| output_rx.try_recv().ok());
            for message in output.into_iter().chain(queued).take(OUTPUT_CHANNEL_CAPACITY) {
                match message {
                    OutputMsg::UserPrompt(input) => {
                        let text = crate::cli::received::echo(&input, crate::render::query_terminal_width(), &crate::render::TerminalRenderer::new());
                        write_history(&stdout_for_future, &mut history, [
                            HistoryPart::Block(text), HistoryPart::Finish,
                        ]);
                    }
                    OutputMsg::TranscriptUpdate { committed, preview } => {
                        write_history(&stdout_for_future, &mut history, committed);
                        prose_preview_for_future
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .update(preview);
                        is_preview_changed = true;
                        // use_output queues history for the same presentation
                        // as the newly rendered preview, never an empty frame.
                    }
                    OutputMsg::Block(text) if text.is_empty() => {
                        history.observe_external("\n");
                        write_iocraft_output(&stdout_for_future, "", true);
                    }
                    OutputMsg::Block(text) => {
                        write_history(&stdout_for_future, &mut history, [HistoryPart::Block(text)]);
                    }
                    OutputMsg::Raw(text) => {
                        history.observe_external(&text);
                        write_iocraft_output(&stdout_for_future, &text, false);
                    }
                    OutputMsg::ToolProgress(text) => {
                        if *tool_progress.read() != text {
                            tool_progress.set(text);
                        }
                    }
                    OutputMsg::Suspend(request) => {
                        *terminal_handoff_for_future
                            .lock()
                            .expect("terminal handoff mutex poisoned") = Some(request);
                        frame.set(frame.get().wrapping_add(1));
                        break;
                    }
                }
            }

            if let Ok(rx) = ui_rx_for_future.lock() {
                loop {
                    match rx.try_recv() {
                    Ok(UiCommand::PromptAccepted(text)) => {
                        input_history::append(&mut prompt_history.write(), &text);
                    }
                    Ok(UiCommand::PermissionMode(mode)) => {
                        if active_permission_mode.read().as_str() != mode.as_str() {
                            active_permission_mode.set(mode.as_str().to_owned());
                        }
                    }
                    Ok(UiCommand::Shutdown) => {
                        should_exit.set(true);
                    }
                        Ok(UiCommand::AgentDirectory(result)) => {
                            tasks_for_future.lock().unwrap_or_else(std::sync::PoisonError::into_inner).peers(result);
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::SetReviews(slot)) => reviews.set(slot),
                        Ok(UiCommand::Attention(state)) => {
                            tasks_for_future.lock().unwrap_or_else(std::sync::PoisonError::into_inner).attention(state);
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::OpenTasks) => {
                            let mut browser = tasks_for_future.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            browser.open();
                            if browser.tab == tasks::TaskTab::Peers {
                                let _ = input_tx_for_future.send(InputEvent::RefreshAgents);
                            }
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::BackgroundTask(event)) => {
                            let changed = tasks_for_future
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .update(event);
                            if changed {
                                frame.set(frame.get().wrapping_add(1));
                            }
                        }
                        Ok(UiCommand::BackgroundTaskError(message)) => {
                            footer_hint
                                .set(Some((message, Instant::now() + Duration::from_secs(3))));
                        }
                        Ok(command @ (UiCommand::ShowQuestion(..) | UiCommand::ShowInteraction(..))) => {
                            let (question, owner, focus) = match command {
                                UiCommand::ShowQuestion(question, owner) => (question, owner, None),
                                UiCommand::ShowInteraction(focus, question) =>
                                    (question, QuestionOwner::Interaction, Some(focus)),
                                _ => unreachable!(),
                            };
                            let is_question_shown =
                                !matches!(*input_slot.read(), InputSlot::TextInput);
                            if is_question_shown && owner != question_owner.get() {
                                // Turn-owned prompts retain priority. Otherwise,
                                // explicit user navigation selects the owner.
                                let displaced = if question_owner.get() == QuestionOwner::Turn {
                                    owner
                                } else {
                                    question_owner.get()
                                };
                                let event = match displaced {
                                    QuestionOwner::Repl | QuestionOwner::Inspector => InputEvent::QuestionSuperseded,
                                    QuestionOwner::Interaction => InputEvent::DismissInteraction,
                                    QuestionOwner::Turn => unreachable!(),
                                };
                                let _ = input_tx_for_future.send(event);
                                if question_owner.get() == QuestionOwner::Turn {
                                    continue;
                                }
                            }
                            question_owner.set(owner);
                            focused_interaction.set(focus);
                            // A request's immutable description belongs to
                            // history. Only its first field presents it; the
                            // live slot owns the current field's controls.
                            // A revisited question was answered, so its
                            // description is already in history.
                            if question.index == 0 && question.initial_value.is_none() {
                                if let Some(description) = &question.description {
                                    let document = prompt_text::render_document(
                                        description,
                                        &question.presentation,
                                        crate::render::query_terminal_width(),
                                    );
                                    write_history(&stdout_for_future, &mut history, [HistoryPart::Block(document)]);
                                }
                            }
                            tasks_for_future
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .close();
                            let slot = if question.force_fuzzy_select
                                || question.options.len() > DIALPAD_MAX_OPTIONS
                            {
                                InputSlot::FuzzySelect(FuzzySelectState::new(question))
                            } else {
                                let cursor = if question.allow_custom_input && question.initial_text().is_some() {
                                    question.options.len()
                                } else {
                                    question.initial_cursor()
                                };
                                dialpad_cursor.set(cursor);
                                dialpad_input.set(question.initial_text().unwrap_or_default());
                                dialpad_checked.set(question.initial_checked());
                                InputSlot::DialPad(question)
                            };
                            input_slot.set(slot);
                            if focused_interaction.read().is_none() && owner != QuestionOwner::Inspector {
                                input_value.set(String::new());
                            }
                        }
                        Ok(UiCommand::CloseInteraction) => {
                            if focused_interaction.read().is_some() {
                                focused_interaction.set(None);
                                input_slot.set(InputSlot::TextInput);
                            }
                        }
                        Ok(UiCommand::ClearQuestion { owner, question_id }) => {
                            let matches = match &*input_slot.read() {
                                InputSlot::DialPad(q) | InputSlot::FuzzySelect(FuzzySelectState { question: q, .. }) => question_id.is_none() || q.question_id == question_id,
                                InputSlot::TextInput => false,
                            };
                            if matches && focused_interaction.read().is_none() && owner.is_none_or(|owner| owner == question_owner.get()) {
                                input_slot.set(InputSlot::TextInput);
                                if question_owner.get() != QuestionOwner::Inspector {
                                    input_value.set(String::new());
                                }
                            }
                        }
                        Ok(UiCommand::SetTip(tip)) => footer_tips.write().set(tip),
                        Ok(UiCommand::SetCacheTip(view)) => {
                            footer_tips.write().status(StatusSource::Cache, view.tip);
                            tasks_for_future
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .set_cache_advice(view.advice, view.actionable);
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::SetWorkspacePosition(label)) => {
                            footer_tips.write().position(label);
                        }
                        Ok(UiCommand::SetStatusTip(source, tip)) => {
                            footer_tips.write().status(source, tip);
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::BeginTurn) => {
                            footer_tips.write().begin_turn();
                            tasks_for_future
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .turn_began();
                        }
                        Ok(UiCommand::SetTurnResult { text, turn, work }) => {
                            turn_result.set(Some((turn, text)));
                            turn_result_work = work;
                            // A fire or another process may have changed the jobs.
                            tasks_for_future
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .refresh_scheduled();
                        }
                        Ok(UiCommand::UpdateTodos(todos)) => {
                            if let Ok(mut items) = todo_items_for_future.lock() {
                                let has_incomplete = todos
                                    .iter()
                                    .any(|t| t.status != runtime::TodoStatus::Completed);
                                if todos.is_empty() {
                                    // Empty list → hide immediately
                                    items.clear();
                                    todo_hide_deadline = None;
                                } else if has_incomplete {
                                    // Has open todos → show, cancel any hide timer
                                    *items = todos;
                                    todo_hide_deadline = None;
                                } else if todo_hide_deadline.is_none() {
                                    // All terminal → start 5s hide timer
                                    *items = todos;
                                    todo_hide_deadline =
                                        Some(Instant::now() + Duration::from_secs(5));
                                } else {
                                    *items = todos;
                                }
                            }
                        }
                        Ok(UiCommand::ToolQueued { id, name, input }) => {
                            if let Ok(mut pending) = pending_for_future.lock() {
                                pending.push(PendingItem::Tool(ToolCard::new(id, &name, &input)));
                            }
                        }
                        Ok(UiCommand::ToolStarted { id, name, input }) => {
                            if let Ok(mut pending) = pending_for_future.lock() {
                                if let Some(PendingItem::Tool(card)) = pending.iter_mut().find(
                                    |item| matches!(item, PendingItem::Tool(card) if card.id == id),
                                ) {
                                    if card.input != input {
                                        card.content =
                                            Arc::new(crate::cli::format::tool_call_start_content(
                                                &name, &input,
                                            ));
                                        card.input = input;
                                    }
                                    card.status = crate::cli::format::ToolStatus::Running;
                                }
                            }
                        }
                        Ok(UiCommand::ToolFinished { id }) => {
                            // Only clear the transient overlay entry. The
                            // finished card's permanent content is written to
                            // scrollback by the render engine on the ordered
                            // `output` channel — never from here — so the
                            // overlay stays a pure projection.
                            if let Ok(mut pending) = pending_for_future.lock() {
                                pending
                                    .retain(|p| !matches!(p, PendingItem::Tool(c) if c.id == id));
                            }
                        }
                        // Waiting for an answer has no spinner-driven redraw.
                        // Input ownership changes must wake their own frame.
                        Ok(UiCommand::InputUpsert { id, display, is_human, delivery }) => {
                            if let Ok(mut pending) = pending_for_future.lock() {
                                let row = PendingItem::Input { id, display, is_human, delivery };
                                if let Some(existing) = pending.iter_mut().find(|item| matches!(item, PendingItem::Input { id: value, .. } if *value == id)) {
                                    *existing = row;
                                } else { pending.push(row); }
                            }
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::InputRemove(id)) => {
                            if let Ok(mut pending) = pending_for_future.lock() {
                                pending.retain(|item| !matches!(item, PendingItem::Input { id: value, .. } if *value == id));
                            }
                            frame.set(frame.get().wrapping_add(1));
                        }
                        Ok(UiCommand::Escape(action)) => escape.set(action),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
            }

            // Auto-hide the TodoSlot 5s after all todos are completed.
            // Refresh elapsed time only in an open running detail, once a second.
            // An invisible task entry introduces no idle rendering churn.
            let shows_running_detail = tasks_for_future
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .shows_running_detail();
            if task_clock_tick.elapsed() >= Duration::from_secs(1) {
                task_clock_tick = Instant::now();
                if shows_running_detail {
                    frame.set(frame.get().wrapping_add(1));
                }
            }
            if let Some(deadline) = todo_hide_deadline {
                if Instant::now() >= deadline {
                    if let Ok(mut items) = todo_items_for_future.lock() {
                        if !items.is_empty() {
                            items.clear();
                            frame.set(frame.get().wrapping_add(1));
                        }
                    }
                    todo_hide_deadline = None;
                }
            }

            // Auto-dismiss footer_hint after deadline.
            let hint_expired = footer_hint
                .read()
                .as_ref()
                .is_some_and(|(_, deadline)| Instant::now() >= *deadline);
            if hint_expired {
                footer_hint.set(None);
            }

            // One lifecycle snapshot drives the status and footer. Foreground
            // activity owns the fast cadence; visible background work has its
            // own at 400ms. Neither records model/task progress.
            // Identical idle State::set calls starve keyboard delivery in iocraft.
            let idx = frame.get();
            let (state, work) = spinner_for_future.lifecycle();
            let now = Instant::now();
            // A turn that has just started shows its first frame at once.
            let is_animating = Animating::when(state).is_some();
            let is_animation_due = is_animating && now >= animation_due;
            if state == EngineState::Idle && background_animation.get() {
                let since = background_since.get_or_insert(now);
                if now.duration_since(*since) >= BACKGROUND_ANIMATION_INTERVAL {
                    background_frame.set(background_frame.get().wrapping_add(1));
                    *since = now;
                }
            } else {
                background_since = None;
            }
            if is_preview_changed || history != previous_history {
                is_preview_changed |= prose_preview_for_future
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .position_after_history(&history);
            }
            if is_animation_due || is_preview_changed {
                frame.set(idx.wrapping_add(1));
                // Any frame redraws the whole status row, so one drawn for new
                // text is an animation frame too. While text keeps arriving
                // the timer adds no frames of its own.
                animation_due = now + ANIMATION_INTERVAL;
            }
            // A result line stays until later work starts. The state cannot
            // say when that is: the line and its own turn's idle state come
            // from two threads, and the line can be first.
            if work != turn_result_work && turn_result.read().is_some() {
                turn_result.set(None);
            }
            if foreground_state.get() != state {
                foreground_state.set(state);
            }
            // Everything on screen that changes with time alone. Whatever sets
            // one of these wakes this loop: a command, an engine state change,
            // or the frame a key press caused.
            deadline = [
                // The status row reads `Sampled` state on this deadline alone.
                is_animating.then_some(animation_due),
                background_since.map(|since| since + BACKGROUND_ANIMATION_INTERVAL),
                shows_running_detail.then(|| task_clock_tick + Duration::from_secs(1)),
                todo_hide_deadline,
                footer_hint.read().as_ref().map(|(_, deadline)| *deadline),
            ]
            .into_iter()
            .flatten()
            .min();
            // Give iocraft a chance to paint the preview (or perform a pending
            // terminal handoff) before taking another ready output batch.
            smol::future::yield_now().await;
        }
    });

    // Exit check: `system` was obtained before the event handler and is
    // NOT captured by the Send closure. The exit flag is set inside the
    // closure; we check it here outside the closure.
    if let Some(request) = terminal_handoff
        .lock()
        .expect("terminal handoff mutex poisoned")
        .take()
    {
        hand_off_terminal(request);
    }
    if *should_exit.read() {
        system.exit();
    }

    // ── Derive ChromeSlots from state ──────────────────────────────────
    let activity_state = foreground_state.get();
    let w = usize::from(term_width);
    let val = input_value.read().clone();
    let current_input_slot = input_slot.read().clone();
    let submitted = *has_submitted.read();
    let turn_active = activity_state != EngineState::Idle;

    let mut browser = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Task events and the slow icon frame invalidate only this bounded row.
    // Both surfaces consume the browser's existing event projection, even idle.
    let completed_turn = turn_result.read().as_ref().map(|(turn, _)| *turn);
    let background_animates = browser.summary().animates_status();
    let background_status = hooks.use_memo(
        || {
            browser
                .summary()
                .status_lines(w, completed_turn, background_frame.get())
        },
        (browser.summary(), w, completed_turn, background_frame.get()),
    );

    // StatusSlot: Foreground > Background > TurnResult > Empty
    let status_slot = if activity_state == EngineState::Running {
        // Reuse the existing status row and shared column layout. No additional
        // live rows can spill into scrollback as tool output grows.
        let progress = tool_progress.read();
        let pending = pending.lock().unwrap();
        let mut tools = ToolActivity {
            progress: progress.as_deref(),
            ..Default::default()
        };
        for item in pending.iter() {
            if let PendingItem::Tool(card) = item {
                if card.status == crate::cli::format::ToolStatus::Running {
                    tools.count += 1;
                    tools.name.get_or_insert(&card.name);
                }
            }
        }
        // Format with the same iocraft width snapshot as the other chrome,
        // including the very first frame after a resize.
        StatusSlot::Active(spinner.render_frame(frame.get(), activity_state, tools, w))
    } else if matches!(activity_state, EngineState::AwaitingInput(_)) {
        // The existing question/approval panel owns this interaction. No
        // animation or duplicate waiting instruction above InputSlot.
        StatusSlot::Empty
    } else if let Some((full, summary)) = &background_status {
        StatusSlot::Background {
            full: full.clone(),
            summary: summary.clone(),
        }
    } else if let Some((_, ref tr)) = *turn_result.read() {
        StatusSlot::TurnResult(tr.clone())
    } else {
        StatusSlot::Empty
    };

    // The frozen document belongs to history; both pickers retain only controls.
    let question = match &current_input_slot {
        InputSlot::DialPad(question) => Some(question),
        InputSlot::FuzzySelect(state) => Some(&state.question),
        InputSlot::TextInput => None,
    };
    // InputSlot rendering
    let (panel_text, prompt_label) = match &current_input_slot {
        InputSlot::TextInput => (None, crate::render::PROMPT_PREFIX),
        InputSlot::DialPad(q) => (
            Some(format_question_panel(
                q,
                dialpad_cursor.get(),
                &dialpad_input.read(),
                &dialpad_checked.read(),
            )),
            "\u{2753} ",
        ),
        InputSlot::FuzzySelect(fs) => (Some(fs.format_panel()), "\u{1f50d} "),
    };

    let perm = active_permission_mode.read().clone();
    let sep = "\u{2500}".repeat(w);
    // The engine publishes this hint on queue transitions. The overlay also
    // contains tool cards and need not be scanned to choose the footer.
    let escape = escape.get();
    let pending_input = escape != EscapeAction::Cancel;
    let keys = if turn_active {
        running_input_controls(escape)
    } else if pending_input {
        "Esc flush · Enter send · ↑ edit queued"
    } else if submitted {
        "/help"
    } else {
        "Type /help for commands"
    };
    let explicit_hint = footer_hint.read().clone();
    let native_hint = explicit_hint.as_ref().map(|(text, _)| text.as_str());
    // Spinner and draft ticks do not change footer content. Keep only the
    // current full/compact pair, invalidating on every visible dependency.
    let (footer_text, footer_summary) = {
        let tips = footer_tips.read();
        let hints = FooterHints {
            transient: native_hint,
            keys,
            has_pending_input: pending_input,
        };
        hooks.use_memo(
            || {
                let render =
                    |permission| Arc::new(tips.render(permission, &browser, turn_active, hints, w));
                (render(&perm), render("compact · enlarge to expand"))
            },
            (
                &*tips,
                &perm,
                browser.footer_label(false),
                browser.footer_label(true),
                browser.focus,
                turn_active,
                hints,
                w,
                crate::render::ColorSupport::detect(),
            ),
        )
    };
    let task_panel = browser.is_panel().then(|| browser.panel(w, usize::MAX));
    let task_focus = browser.focus;
    drop(browser);

    // The host sends a bounded summary on journal or review focus changes.
    // Neither keystrokes nor animation frames need to revisit its requests.
    let (attention_slot, attention_background) = {
        let reviews = reviews.read();
        // A hidden slot has one stable cache entry, even across resizes.
        let visible = w >= ChromeLayout::MIN_WIDTH
            && !matches!(*reviews, AttentionSlot::Empty)
            && task_panel.is_none()
            && (question.is_none() || focused_interaction.read().is_some());
        let preview = visible.then_some((&*reviews, w));
        hooks.use_memo(
            || preview.map_or_else(Default::default, |(slot, width)| slot.render(width)),
            preview,
        )
    };

    let todos = if task_panel.is_some() {
        Vec::new()
    } else {
        todo_items.lock().map_or_default(|items| items.clone())
    };
    // PendingSlot projects tools and queued messages in arrival order. It
    // never commits history: completed cards and flushed messages have their
    // existing transcript owners.
    let pending_items = if task_panel.is_some() {
        Vec::new()
    } else {
        pending.lock().map_or_default(|items| items.clone())
    };
    let queued = pending_items
        .iter()
        .filter(|item| matches!(item, PendingItem::Input { .. }))
        .count();
    let running = pending_items.len() - queued;
    let pending_summary = if pending_items.is_empty() {
        String::new()
    } else {
        format!("{running} running · {queued} pending")
    };
    // Decode semantic initial styles before measurement. Painting consumes the
    // same spans, so explicit resets never acquire a parent fallback color.
    let chrome_theme = crate::render::theme();
    let chrome_border = chrome_theme
        .style(TextRole::Border)
        .foreground_color
        .and_then(ansi_text::ui_color);
    let question_style = chrome_theme.style(TextRole::Brand);
    // Rows without a marker start their text right of the gutter. The brand
    // spinner is the active status's marker; background status places its own.
    let gutter =
        |text: &Arc<StyledText>| Arc::new(crate::render::text_layout::wrap_in_gutter(text, w));
    let status_text = match &status_slot {
        StatusSlot::Active(s) => ansi(s),
        StatusSlot::Background { full, .. } => full.clone(),
        StatusSlot::TurnResult(s) => gutter(s),
        StatusSlot::Empty => Arc::default(),
    };
    let status_summary = match &status_slot {
        StatusSlot::Active(_) => gutter(&ansi("Status: turn active")),
        StatusSlot::Background { summary, .. } => summary.clone(),
        StatusSlot::TurnResult(_) => gutter(&ansi("Status: last turn (collapsed)")),
        StatusSlot::Empty => Arc::default(),
    };
    let heading = gutter(&ansi_with_style(
        question.map_or_default(|q| {
            let title = q.title.as_ref().map(|title| format!("[{title}]"));
            if q.description.is_some() {
                format!(
                    "{} · Ctrl+O view full text",
                    title.as_deref().unwrap_or("Review document")
                )
            } else {
                title.unwrap_or_default()
            }
        }),
        question_style,
    ));
    let mut controls = if let Some(panel) = task_panel.clone() {
        ansi(panel)
    } else {
        ansi(panel_text.unwrap_or_default())
    };

    // Match the editor's reserved cursor column and trailing empty lines.
    // This memo invalidates only on draft/width, never spinner or task ticks.
    let desired_text_rows = hooks.use_memo(
        || {
            let width = w.saturating_sub(3).max(1);
            // Printable ASCII and the cursor each occupy one column. Keep
            // iocraft authoritative for every other draft and for wrapping.
            if val.len() < width && val.bytes().all(|b| (b' '..=b'~').contains(&b)) {
                return 1;
            }
            let content = format!("{val}\u{2588}");
            element! { Text(content) }
                .render(Some(width))
                .height()
                .max(1)
        },
        (&val, w),
    );
    let mut measured = measurements.write();
    measured.begin(w);
    let heading_rows = measured.rows(&heading);
    let mut controls_rows = measured.rows(&controls);
    let input_row_count = if task_panel.is_some() {
        0
    } else {
        match &current_input_slot {
            InputSlot::TextInput => desired_text_rows,
            InputSlot::DialPad(_) => 0,
            InputSlot::FuzzySelect(fs) => {
                measured.rows(&ansi(format!("{prompt_label}{}", fs.filter)))
            }
        }
    };
    let layout = ChromeLayout::allocate(
        w,
        term_height as usize,
        heading_rows + controls_rows + input_row_count,
        [
            Slot {
                minimum_full_rows: 0,
                full: ansi(render_pending_overlay(
                    &pending_items,
                    10,
                    w,
                    activity_state == EngineState::Running && is_pulse_low_now(),
                )),
                summary: gutter(&ansi(pending_summary)),
            },
            Slot {
                // Retain main's stable spinner/result height while the
                // shared allocator owns all slot and prose row accounting.
                minimum_full_rows: if status_text.text.is_empty() {
                    0
                } else {
                    128usize.div_ceil(w.max(1))
                },
                full: status_text,
                summary: status_summary.clone(),
            },
            Slot {
                minimum_full_rows: 0,
                full: gutter(&ansi(crate::cli::format::todo::panel(
                    &todos,
                    10,
                    w.saturating_sub(crate::render::GUTTER_COLS),
                ))),
                summary: gutter(&ansi(crate::cli::format::todo::panel(
                    &todos,
                    0,
                    w.saturating_sub(crate::render::GUTTER_COLS),
                ))),
            },
            attention_slot,
            Slot {
                minimum_full_rows: 0,
                full: footer_text,
                summary: footer_summary,
            },
        ],
        format!(
            "{running} tools · {queued} queued · {} todos · {}",
            todos.len(),
            if matches!(status_slot, StatusSlot::Background { .. }) {
                status_summary.text.clone()
            } else {
                format!(
                    "{} status",
                    usize::from(!matches!(status_slot, StatusSlot::Empty))
                )
            }
        ),
        &mut measured,
    );
    // Do not wake the canvas when the allocator has hidden this row/icon or
    // a question owns input. This presentation flag derives from the same
    // task summary; it is neither a task registry nor an engine lifecycle.
    *background_animation.write() = background_animates
        && matches!(status_slot, StatusSlot::Background { .. })
        && matches!(current_input_slot, InputSlot::TextInput)
        && layout.status.rows > 0
        && layout
            .status
            .content
            .text
            .starts_with(crate::render::activity::spinner_frame(
                background_frame.get(),
            ));
    // A frame may have moved a deadline the loop sleeps on: a key press sets a
    // timed hint or opens a task clock, and the flag above starts an animation.
    wake.notify();
    if task_panel.is_some() {
        // The browser chooses its visible rows from the shared allocation.
        // Its lazy output cache survives both projections; fixed controls are
        // still checked below rather than being clipped or blindly operable.
        controls = ansi(
            tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .panel(w, layout.input_rows),
        );
        controls_rows = measured.rows(&controls);
    }
    let input_layout = InputLayout::allocate(
        layout.input_rows,
        [heading_rows, controls_rows, input_row_count],
    );
    measured.end();
    drop(measured);
    let input_warning = layout.warning.clone().or_else(|| {
        ((!matches!(current_input_slot, InputSlot::TextInput) || task_panel.is_some())
            && !input_layout.fits_controls)
            .then(|| "Enlarge terminal to review; Ctrl+C cancels".to_string())
    });
    let reviewable = input_warning.is_none();
    input_frame.set_enabled(reviewable);
    let editor_focused = reviewable
        && matches!(current_input_slot, InputSlot::TextInput)
        && matches!(
            task_focus,
            TaskFocus::Input | TaskFocus::Footer | TaskFocus::Tip
        );
    editor_frame.set_enabled(editor_focused);
    if input_reviewable.get() != reviewable {
        input_reviewable.set(reviewable);
    }
    let visible = if reviewable {
        input_layout
    } else {
        InputLayout::default()
    };
    let row_height = |rows: usize| {
        u32::try_from(rows).expect("allocated chrome rows fit the terminal's u16 geometry")
    };

    let preview_text = (|| {
        let mut state = prose_preview
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.is_active()
            || !reviewable
            || task_panel.is_some()
            || !matches!(&current_input_slot, InputSlot::TextInput)
        {
            return None;
        }
        state.layout(w, layout.preview_rows)
    })();
    let preview_rows = preview_text
        .as_ref()
        .map_or(0, |text| text.text.lines().count());
    let slot_width = Size::Length(u32::from(term_width));
    // Styling changes the existing editor, never the owner of terminal history.
    // The shade replaces the separator lines only where it is drawn. Without
    // color (NO_COLOR, or a palette too small for a shade) there is no
    // surface: the lines are the editor's boundary and its text keeps the
    // terminal's own colors.
    let prompt_style = Some(crate::render::theme().prompt_style())
        .filter(|style| style.background_color.is_some());
    let input_background = prompt_style
        .and_then(|style| style.background_color)
        .and_then(ansi_text::ui_color);
    let input_foreground = prompt_style
        .and_then(|style| style.foreground_color)
        .and_then(ansi_text::ui_color);
    // Present an empty live frame before exiting. iocraft otherwise retains
    // its last canvas, leaving status/todos above the next resumed session.
    // The ordinary history writer has already committed conversation output.
    if *should_exit.read() {
        return element! { View(height: 0) };
    }
    element! {
        View(width: u32::from(term_width), flex_direction: FlexDirection::Column,
            max_height: u32::from(term_height.saturating_sub(1)), overflow: Overflow::Hidden) {
            // Keep the preview parent mounted across streaming handoff so it
            // cannot shift the editor's component identity.
            View(flex_direction: FlexDirection::Column, width: slot_width,
                height: Size::Length(row_height(preview_rows))) {
                #(preview_text.map(|text| element! { RichText(content: text, wrap: TextWrap::NoWrap, width: slot_width) }))
            }
            View(height: row_height(layout.gap), flex_shrink: 0.0)
            #(row_text("pending", layout.pending.content, layout.pending.rows))
            #(row_text("status", layout.status.content, layout.status.rows))
            // TodoSlot owns semantic spans; separator grey is not its
            // fallback for terminal-foreground counts or descriptions.
            #(row_text("todo", layout.todo.content, layout.todo.rows))
            #(ansi_text::row_text_on("attention", layout.attention.content, layout.attention.rows,
                attention_background.and_then(ansi_text::ui_color)))
            #((layout.separators > 0).then(|| element! {
                View(height: row_height(layout.separators), flex_shrink: 0.0, background_color: input_background) {
                    #(input_background.is_none().then(|| element! { Text(content: sep.clone(), color: chrome_border, wrap: TextWrap::NoWrap) }))
                }
            }))
            #((!reviewable && layout.input_rows > 0).then(|| element! {
                View(height: row_height(layout.input_rows), flex_shrink: 0.0, overflow: Overflow::Hidden) {
                    Text(content: input_warning.unwrap_or_default(), color: chrome_theme.style(TextRole::Warning).foreground_color.and_then(ansi_text::ui_color))
                }
            }))
            #(row_text("heading", heading, visible.heading))
            #(row_text("controls", controls, visible.controls))
            // The editor stays mounted even with zero allocated rows so a
            // shrink/grow cannot discard its cursor, draft or edit ownership.
            View(height: row_height(visible.editor), flex_direction: FlexDirection::Column, flex_shrink: 0.0, overflow: Overflow::Hidden, background_color: input_background) {
            // A question changes focus, never the editor's component identity.
            // Keep its cursor and pasted draft while the question owns the keys.
            View(height: row_height(if task_panel.is_none() && matches!(current_input_slot, InputSlot::TextInput) { visible.editor } else { 0 }), overflow: Overflow::Hidden) {
            #({
                let tasks_for_edit = Arc::clone(&tasks);
                let mut input_history = input_history::InputHistory {
                    history: prompt_history,
                    selected: history_cursor,
                    saved_input,
                    dequeue: dequeue_hook.clone(),
                    pending: Arc::clone(&pending),
                };
                let input_tx_for_edit = input_tx.clone();
                let on_edit: TextInputEditHandler = Box::new(move |event, current, cursor| {
                    if matches!(event, TerminalEvent::Key(KeyEvent { code: KeyCode::Char('c'), modifiers, .. })
                        if modifiers.contains(KeyModifiers::CONTROL)) {
                        interrupt(&input_tx_for_edit);
                        return Some(TextInputEdit { value: String::new(), cursor_offset: 0 });
                    }
                    // Read focus at event time: several keys can arrive before
                    // the next render. TextInput remains the only draft editor.
                    let mut browser = tasks_for_edit.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let edits_draft = match event {
                        TerminalEvent::BracketedPaste(_) => true,
                        TerminalEvent::Key(KeyEvent { code: KeyCode::Char(_), modifiers, .. }) =>
                            !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
                        _ => false,
                    };
                    if matches!(browser.focus, TaskFocus::Footer | TaskFocus::Tip) && edits_draft {
                        browser.close();
                    }
                    if matches!(event, TerminalEvent::Key(KeyEvent {code, modifiers, ..})
                        if review_shortcut(*code, *modifiers, &reviews.read()))
                        || !reviewable || browser.focus != TaskFocus::Input
                        || !matches!(*input_slot.read(), InputSlot::TextInput) {
                        return Some(TextInputEdit { value: input_value.read().clone(), cursor_offset: cursor });
                    }
                    drop(browser);
                    if let Some(edit) = input_history.edit(event, current, cursor) {
                        return Some(edit);
                    }
                    match event {
                        TerminalEvent::Key(KeyEvent { code, modifiers, .. })
                            if (*code == KeyCode::Enter && !modifiers.contains(KeyModifiers::SHIFT))
                                || (*code == KeyCode::Tab && !modifiers.contains(KeyModifiers::CONTROL)
                                    && !current.starts_with('/')) => {
                            let store = paste_store.read().clone();
                            if let Some(event) = enter_key_event_for_value(current, &store) {
                                if !*has_submitted.read() { has_submitted.set(true); }
                                let event = match event {
                                    InputEvent::Exit => { should_exit.set(true); InputEvent::Exit }
                                    InputEvent::Submit { text, display, pasted } => {
                                        paste_store.write().clear();
                                        next_paste_id.set(1);
                                        let trimmed = text.trim();
                                        // Commands belong to the terminal editor. Model
                                        // input arrives from the engine after admission,
                                        // in the same order for terminal and ACP callers.
                                        if trimmed.starts_with('/') || trimmed.starts_with('!') {
                                            input_history::append(&mut input_history.history.write(), trimmed);
                                        }
                                        if *code == KeyCode::Tab { InputEvent::Queue { text, display, pasted } }
                                        else { InputEvent::Submit { text, display, pasted } }
                                    }
                                    _ => unreachable!("plain input cannot answer a panel"),
                                };
                                let _ = input_tx_for_edit.send(event);
                                input_history.selected.set(None);
                                input_history.saved_input.set(String::new());
                                Some(TextInputEdit { value: String::new(), cursor_offset: 0 })
                            } else { Some(TextInputEdit { value: current.to_string(), cursor_offset: cursor }) }
                        }
                        // Image paste: an empty bracketed paste (Cmd+V on macOS
                        // with only an image on the clipboard), or Ctrl+V/Alt+V.
                        TerminalEvent::BracketedPaste(pasted) if pasted.is_empty() => {
                            match crate::clipboard_image::read_image_for_paste() {
                                Ok(Some(path)) => {
                                    let mut id = next_paste_id.get();
                                    let edit = insert_image_placeholder(current, cursor, &path, &mut id, &mut paste_store.write());
                                    next_paste_id.set(id);
                                    Some(edit)
                                }
                                Ok(None) => None,
                                Err(error) => {
                                    footer_tips.write().set(engine_core::Tip {
                                        priority: engine_core::TipPriority::Normal,
                                        message: format!("Could not read the clipboard: {error}"),
                                    });
                                    None
                                }
                            }
                        }
                        TerminalEvent::Key(KeyEvent { code: KeyCode::Char(key), modifiers, kind, .. })
                            if key.eq_ignore_ascii_case(&'v')
                                && modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                                && *kind != KeyEventKind::Release => {
                            let unchanged = TextInputEdit { value: current.to_string(), cursor_offset: cursor };
                            if crate::clipboard_image::is_held_repeat(current) {
                                return Some(unchanged);
                            }
                            let message = match crate::clipboard_image::read_image() {
                                Ok(Some(path)) => {
                                    let mut id = next_paste_id.get();
                                    let edit = insert_image_placeholder(current, cursor, &path, &mut id, &mut paste_store.write());
                                    next_paste_id.set(id);
                                    crate::clipboard_image::note_paste_key(&edit.value);
                                    return Some(edit);
                                }
                                Ok(None) => crate::clipboard_image::NO_IMAGE_NOTICE.to_string(),
                                Err(error) => format!("Could not read the clipboard: {error}"),
                            };
                            crate::clipboard_image::note_paste_key(current);
                            footer_tips.write().set(engine_core::Tip {
                                priority: engine_core::TipPriority::Normal,
                                message,
                            });
                            Some(unchanged)
                        }
                        TerminalEvent::BracketedPaste(pasted) => {
                            let mut id = next_paste_id.get();
                            let mut store = paste_store.write();
                            let insertion = apply_paste_to_buffer("", pasted, &mut id, &mut store);
                            next_paste_id.set(id);
                            Some(TextInputEdit {
                                value: format!("{}{}{}", &current[..cursor], insertion, &current[cursor..]),
                                cursor_offset: cursor + insertion.len(),
                            })
                        }
                        _ => None,
                    }
                });
                element! {
                    View(flex_direction: FlexDirection::Row, height: 100pct, width: 100pct) {
                        View(width: 2, flex_shrink: 0.0) { Text(content: prompt_label, color: input_foreground) }
                        TextInput(
                            color: input_foreground,
                            value: val,
                            has_focus: editor_focused,
                            multiline: true,
                            auto_grow: false,
                            on_edit: Some(on_edit),
                            on_change: move |new_val: String| {
                                input_value.set(new_val);
                            },
                        )
                    }
                }
            })
            }
            #(if task_panel.is_none() {
                if let InputSlot::FuzzySelect(fs) = &current_input_slot {
                    Some(element! {
                        View(flex_direction: FlexDirection::Row, height: row_height(visible.editor)) {
                            Text(content: prompt_label, color: input_foreground)
                            Text(content: fs.filter.clone(), color: input_foreground)
                        }
                    })
                } else { None }
            } else { None })
            }
            // Separator
            #((layout.separators > 0).then(|| element! {
                View(height: row_height(layout.separators), flex_shrink: 0.0, background_color: input_background) {
                    #(input_background.is_none().then(|| element! { Text(content: sep, color: chrome_border, wrap: TextWrap::NoWrap) }))
                }
            }))
            // FooterSlot
            #(row_text("footer", layout.footer.content, layout.footer.rows))
        }
    }
}

/// Compose the ordered parts before serializing whole physical lines to iocraft.
fn write_history(
    stdout: &StdoutHandle,
    layout: &mut LayoutPolicy,
    parts: impl IntoIterator<Item = HistoryPart>,
) {
    let mut batch = String::new();
    for part in parts {
        layout.write(part, |text| batch.push_str(text));
    }
    if !batch.is_empty() {
        write_iocraft_output(stdout, &batch, false);
    }
}

/// Adapt the shared line framing to iocraft for every captured/output stream.
fn write_iocraft_output(stdout: &StdoutHandle, text: &str, terminated: bool) {
    split_lines(
        text,
        terminated,
        crate::render::query_terminal_width(),
        |op| match op {
            OutputOp::Println(line) => stdout.println(line),
            OutputOp::Print(chunk) => stdout.print(chunk),
        },
    );
}

/// Spawn the iocraft REPL UI on a dedicated thread and return a handle
/// for the coordinator to communicate with it.
///
/// The coordinator reads `InputEvent`s from `ReplHandle::input_rx` and
/// sends output text via `ReplHandle::output`. The spinner state is
/// shared so the runner thread can update it atomically.
pub fn spawn_repl_ui(
    permission_mode: &str,
    startup_banner: &str,
    todo_items: Vec<runtime::Todo>,
    input_history: Vec<String>,
    dequeue_hook: Option<UpArrowDequeueHook>,
    completions: Arc<Mutex<commands::CompletionContext>>,
    turn_result: Option<(&crate::render::StyledLine, u32)>,
) -> ReplHandle {
    let (output_tx, output_rx) = smol::channel::bounded(OUTPUT_CHANNEL_CAPACITY);
    let (input_tx, input_rx) = mpsc::sync_channel::<InputEvent>(16);
    let (wake, wake_listener) = wake::channel();
    let (ui_tx, ui_rx) = wake::queue::<UiCommand>(&wake, 16);
    let spinner = ActivityState::new(&wake);

    let stderr_redir = Local::new(None);
    let stderr_redir_for_thread = Arc::clone(&stderr_redir);

    let mut initial_history = LayoutPolicy::default();
    initial_history.observe_external(startup_banner);
    initial_history.observe_external("\n");
    let ctx = ReplContext {
        tasks: Local::new({
            let mut browser = TaskBrowser::default();
            browser.refresh_scheduled();
            browser
        }),
        prose_preview: Local::new(ProsePreview::default()),
        initial_history,
        output_rx,
        terminal_handoff: Local::new(None),
        ui_rx: Local::new(ui_rx),
        wake,
        wake_listener,
        input_tx: input_tx.clone(),
        spinner: spinner.clone(),
        permission_mode: permission_mode.to_string(),
        stderr_redir,
        todo_items: Local::new(todo_items),
        pending: Local::new(Vec::new()),
        input_history: Arc::new(input_history),
        completions: ReadOnInput::new(completions),
        initial_turn_result: turn_result.map(|(text, turn)| (turn, Arc::new(text.structured()))),
        dequeue_hook: dequeue_hook.map(ReadOnInput::new),
    };

    let banner = startup_banner.to_string();
    let join_handle = std::thread::Builder::new()
        .name("repl-ui".into())
        .spawn(move || {
            // Print banner before entering the render loop so the user sees
            // session info in the scrollback. iocraft's render_loop enters
            // raw mode immediately, so we print first.
            // Through the shared line framing, like all later history, so a
            // replayed row's background fill is erased rather than written.
            let _ = crate::render::output::write_stdout(&format!("{banner}\n"));

            // Activate stderr redirect before entering raw mode so that
            // any library writing to fd 2 is captured and routed through
            // the iocraft stdout handle by the UI loop when they arrive.
            if let Ok(mut guard) = stderr_redir_for_thread.lock() {
                *guard = stderr_redirect::StderrRedirect::activate();
            }

            let mut app = element! {
                ContextProvider(value: Context::owned(ctx)) {
                    ReplApp
                }
            };
            // An error ends the session: see the input bridge, which asks for
            // the exit, and the shutdown, which reports the error.
            smol::block_on(
                app.render_loop()
                    .stdout(crate::render::output::WaitingStdout::new())
                    .enable_bracketed_paste()
                    .ignore_ctrl_c(),
            )
        })
        .expect("spawn repl-ui thread");
    // Small delay to let the render loop enter raw mode before the
    // coordinator starts sending events.
    std::thread::sleep(std::time::Duration::from_millis(50));

    ReplHandle {
        output: OutputSender { tx: output_tx },
        ui: UiCommandSender {
            tx: ui_tx,
            activity: spinner.clone(),
        },
        input_rx,
        spinner,
        ui_thread: Some(join_handle),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commands::suggest_slash_commands;

    fn tool_card(id: &str, name: &str) -> ToolCard {
        ToolCard::new(id.to_string(), name, "{}")
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if n.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn pending_overlay_empty_when_nothing_pending() {
        assert_eq!(render_pending_overlay(&[], 40, 80, false), "");
    }

    #[test]
    fn pending_overlay_reports_tools_when_cards_have_no_budget() {
        let plain = strip_ansi(&render_pending_overlay(
            &[PendingItem::Tool(tool_card("1", "bash"))],
            0,
            80,
            false,
        ));
        assert!(plain.contains("+1 more tools"), "{plain}");
    }

    #[test]
    fn pending_overlay_renders_one_card_per_running_call() {
        let items = vec![
            PendingItem::Tool(tool_card("1", "bash")),
            PendingItem::Tool(tool_card("2", "read_file")),
        ];
        let plain = strip_ansi(&render_pending_overlay(&items, 40, 80, false));
        // Each in-flight call is an open L-frame card (╭─ header … ╎).
        assert_eq!(plain.matches("╭─").count(), 2, "{plain}");
        // Headers show the canonical tool label (`Bash`, `Read`) — the SAME
        // label the completed scrollback card resolves, so a tool never
        // changes case when it finishes.
        assert!(plain.contains("Bash"), "{plain}");
        assert!(plain.contains("Read"), "{plain}");
    }

    #[test]
    fn pending_overlay_interleaves_tools_and_messages_in_arrival_order() {
        // A tool, then a queued message, then another tool — the overlay shows
        // them in arrival order, not grouped into two panes.
        let items = vec![
            PendingItem::Tool(tool_card("1", "bash")),
            PendingItem::Input {
                display: "Message from mac-ai: hi".to_string(),
                is_human: false,
                id: 0,
                delivery: engine_events::InputDelivery::Queue,
            },
            PendingItem::Tool(tool_card("2", "read_file")),
        ];
        let plain = strip_ansi(&render_pending_overlay(&items, 40, 80, false));
        let bash_at = plain.find("Bash").expect("bash card");
        let msg_at = plain.find("Message from mac-ai").expect("queued message");
        let read_at = plain.find("Read").expect("read card");
        assert!(
            bash_at < msg_at && msg_at < read_at,
            "arrival order tool→message→tool must be preserved: {plain}"
        );
        assert!(plain.contains("↳ queued:"), "message line marker: {plain}");
    }

    #[test]
    fn pending_overlay_collapses_overflow_beyond_height_budget() {
        // The full projection has a ten-line card budget. Each card is 3 lines
        // (╭─ / │ / ╎ — bash with a "{}" input has a $ body line), so ~3 cards
        // fit and the rest collapse into a "+N more pending" line.
        let items: Vec<PendingItem> = (0..8)
            .map(|i| PendingItem::Tool(tool_card(&i.to_string(), "bash")))
            .collect();
        let plain = strip_ansi(&render_pending_overlay(&items, 10, 80, false));
        assert!(
            plain.contains("more tools"),
            "expected overflow summary: {plain}"
        );
        let shown = plain.matches("╭─").count();
        assert!((1..8).contains(&shown), "shown={shown}: {plain}");
    }

    fn question_with_options() -> QuestionPromptView {
        QuestionPromptView {
            question_id: None,
            presentation: runtime::QuestionPresentation::Question,
            title: Some("Setup".to_string()),
            description: None,
            index: 0,
            total: 1,
            prompt: "Pick one".to_string(),
            options: vec![
                QuestionOptionView {
                    label: "Project".to_string(),
                    value: "project".to_string(),
                    description: None,
                    recommended: true,
                    is_navigable: false,
                },
                QuestionOptionView {
                    label: "User".to_string(),
                    value: "user".to_string(),
                    description: None,
                    recommended: false,
                    is_navigable: false,
                },
            ],
            allow_custom_input: false,
            custom_input_hint: None,
            force_fuzzy_select: false,
            back_value: None,
            initial_value: None,
            multi_select: false,
        }
    }

    #[test]
    fn enter_in_normal_mode_routes_submit() {
        assert_eq!(
            enter_key_event_for_value("hello", &std::collections::HashMap::new()),
            Some(InputEvent::Submit {
                text: "hello".to_string(),
                display: "hello".to_string(),
                pasted: Vec::new(),
            })
        );
    }

    #[test]
    fn question_panel_marks_selected_option() {
        let panel = StyledText::from_ansi(&format_question_panel(
            &question_with_options(),
            1,
            "",
            &BTreeSet::new(),
        ))
        .text;

        assert!(panel.contains(" [1] Project (recommended)"));
        assert!(panel.contains("> [2] User"));
    }

    #[test]
    fn question_hints_only_offer_active_digit_shortcuts() {
        let mut question = question_with_options();
        let panel =
            StyledText::from_ansi(&format_question_panel(&question, 0, "", &BTreeSet::new())).text;
        assert!(panel.contains("1-2 quick select"));
        question.options.truncate(1);
        let panel =
            StyledText::from_ansi(&format_question_panel(&question, 0, "", &BTreeSet::new())).text;
        assert!(!panel.contains("quick select"));
        assert!(panel.contains("Enter confirm"));
    }

    #[test]
    fn custom_input_row_is_selectable_past_last_option() {
        let mut question = question_with_options();
        question.allow_custom_input = true;
        question.custom_input_hint = Some("type a comment".to_string());

        // Cursor on the `[+]` row (index == options.len()) marks it; empty buffer
        // shows a caret + the hint. This is the row Up/Down reach and typing
        // fills in-place.
        let panel = StyledText::from_ansi(&format_question_panel(
            &question,
            question.options.len(),
            "",
            &BTreeSet::new(),
        ))
        .text;
        assert!(panel.contains("> [+]"));
        assert!(panel.contains("type a comment"));
        assert!(panel.contains("  [1] Project"));
        assert!(panel.contains("  [2] User"));
    }

    fn multi_select_question() -> QuestionPromptView {
        let mut question = question_with_options();
        question.multi_select = true;
        question
    }

    #[test]
    fn multi_select_panel_marks_every_chosen_option_and_counts_them() {
        let question = multi_select_question();
        let chosen = BTreeSet::from([1]);
        let panel = StyledText::from_ansi(&format_question_panel(&question, 0, "", &chosen)).text;
        assert!(panel.contains("> [1] \u{2610} Project"), "{panel}");
        assert!(panel.contains("  [2] \u{2611} User"), "{panel}");
        assert!(panel.contains("  [Submit] (1 chosen)"), "{panel}");
        assert!(panel.contains("Enter/Space/1-2 choose"), "{panel}");
        assert!(panel.contains("[Submit] sends"), "{panel}");
        assert!(!panel.contains("quick select"), "{panel}");
        assert!(!panel.contains("Enter confirm"), "{panel}");
        let on_submit =
            StyledText::from_ansi(&format_question_panel(&question, 2, "", &chosen)).text;
        assert!(on_submit.contains("> [Submit] (1 chosen)"), "{on_submit}");
        // A single-choice question keeps its rows and hints unchanged.
        let single = StyledText::from_ansi(&format_question_panel(
            &question_with_options(),
            0,
            "",
            &chosen,
        ))
        .text;
        assert!(
            single.contains("> [1] Project") && single.contains("quick select"),
            "{single}"
        );
    }

    /// Enter on an option chooses it and sends nothing: a key that picks an
    /// option must not also send the answer. Only the Submit row sends.
    #[test]
    fn multi_select_enter_chooses_and_only_the_submit_row_sends() {
        let sent = |enter: MultiSelectEnter| match enter {
            MultiSelectEnter::Send(answer) => multi_select_values(&answer),
            other => panic!("expected an answer, got {other:?}"),
        };
        let question = multi_select_question();
        assert_eq!(question.last_row(), 2, "the Submit row follows the options");
        assert_eq!(
            question.multi_select_enter(0, &BTreeSet::new(), ""),
            MultiSelectEnter::Toggle(0)
        );
        assert_eq!(
            question.multi_select_enter(1, &BTreeSet::from([1]), ""),
            MultiSelectEnter::Toggle(1)
        );
        assert_eq!(
            question.multi_select_enter(2, &BTreeSet::new(), ""),
            MultiSelectEnter::Stay,
            "nothing chosen, nothing sent"
        );
        assert_eq!(
            sent(question.multi_select_enter(2, &BTreeSet::from([1, 0]), "")),
            Some(vec!["project".to_string(), "user".to_string()])
        );

        let mut typed = multi_select_question();
        typed.allow_custom_input = true;
        assert_eq!(typed.last_row(), 3, "the typed row, then Submit");
        assert_eq!(
            typed.multi_select_enter(2, &BTreeSet::from([0]), " typed "),
            MultiSelectEnter::GoTo(3),
            "Enter finishes a typed answer without sending it"
        );
        assert_eq!(
            typed.multi_select_enter(2, &BTreeSet::from([0]), "  "),
            MultiSelectEnter::Stay
        );
        assert_eq!(
            sent(typed.multi_select_enter(3, &BTreeSet::from([0]), " typed ")),
            Some(vec!["project".to_string(), "typed".to_string()])
        );
        assert_eq!(
            sent(typed.multi_select_enter(3, &BTreeSet::new(), "only typed")),
            Some(vec!["only typed".to_string()])
        );

        // A single-choice question has no Submit row.
        let mut single = question_with_options();
        assert_eq!(single.last_row(), 1);
        single.allow_custom_input = true;
        assert_eq!(single.last_row(), 2);
    }

    /// The filterable list behaves the same: Enter chooses, the Submit row
    /// below the last option sends, and a filter that matches nothing is a
    /// typed answer sent with the chosen options.
    #[test]
    fn multi_select_list_enter_chooses_and_submit_sends() {
        let mut fuzzy = FuzzySelectState::new(multi_select_question());
        assert_eq!(fuzzy.enter(), None, "Enter on an option sends nothing");
        assert_eq!(fuzzy.checked, BTreeSet::from([0]));
        fuzzy.move_down();
        fuzzy.move_down();
        assert!(fuzzy.on_submit_row());
        fuzzy.move_down();
        assert!(fuzzy.on_submit_row(), "Submit is the last row");
        let panel = StyledText::from_ansi(&fuzzy.format_panel()).text;
        assert!(panel.contains("> [Submit] (1 chosen)"), "{panel}");
        assert_eq!(
            fuzzy
                .enter()
                .and_then(|answer| multi_select_values(&answer)),
            Some(vec!["project".to_string()])
        );

        let mut question = multi_select_question();
        question.allow_custom_input = true;
        let mut fuzzy = FuzzySelectState::new(question);
        fuzzy.toggle();
        fuzzy.filter = "zz top".to_string();
        fuzzy.apply_filter();
        assert!(fuzzy.on_submit_row(), "no option is left to choose");
        assert_eq!(
            fuzzy
                .enter()
                .and_then(|answer| multi_select_values(&answer)),
            Some(vec!["project".to_string(), "zz top".to_string()])
        );

        // A single-choice list still sends the highlighted option at once.
        let mut single = FuzzySelectState::new(question_with_options());
        single.move_down();
        single.move_down();
        assert_eq!(single.enter().as_deref(), Some("user"));
    }

    #[test]
    fn a_multi_select_answer_is_never_confused_with_typed_text() {
        let values = vec!["a".to_string(), "b, c".to_string()];
        assert_eq!(
            multi_select_values(&multi_select_answer(&values)),
            Some(values)
        );
        assert_eq!(multi_select_values(r#"["a","b"]"#), None);
        assert_eq!(multi_select_values("project"), None);
    }

    #[test]
    fn going_back_restores_a_typed_answer_sent_with_the_choices() {
        let mut question = multi_select_question();
        question.allow_custom_input = true;
        question.initial_value = Some(multi_select_answer(&[
            "user".to_string(),
            "typed text".to_string(),
        ]));
        assert_eq!(question.initial_checked(), BTreeSet::from([1]));
        assert_eq!(question.initial_text().as_deref(), Some("typed text"));
    }

    #[test]
    fn going_back_to_a_multi_select_question_restores_its_choices() {
        let mut question = multi_select_question();
        question.initial_value = Some(multi_select_answer(&["user".to_string()]));
        assert_eq!(question.initial_checked(), BTreeSet::from([1]));
        assert_eq!(
            question.initial_text(),
            None,
            "the encoded answer is not typed text"
        );
        let mut fuzzy = FuzzySelectState::new(question);
        assert_eq!(fuzzy.checked, BTreeSet::from([1]));
        fuzzy.toggle();
        fuzzy.move_down();
        fuzzy.toggle();
        assert_eq!(fuzzy.checked, BTreeSet::from([0]));
        let panel = StyledText::from_ansi(&fuzzy.format_panel()).text;
        assert!(
            panel.contains("\u{2611} Project") && panel.contains("(1 chosen)"),
            "{panel}"
        );
        fuzzy.move_down();
        assert_eq!(
            fuzzy
                .enter()
                .and_then(|answer| multi_select_values(&answer)),
            Some(vec!["project".to_string()])
        );
    }

    #[test]
    fn custom_input_row_shows_typed_buffer_in_place() {
        let mut question = question_with_options();
        question.allow_custom_input = true;

        // With a non-empty buffer, the `[+]` row renders the typed text (with a
        // caret when selected) instead of the hint — no slot switch needed.
        let on_row = StyledText::from_ansi(&format_question_panel(
            &question,
            question.options.len(),
            "hi there",
            &BTreeSet::new(),
        ))
        .text;
        assert!(on_row.contains("> [+] hi there"));
        let off_row = StyledText::from_ansi(&format_question_panel(
            &question,
            0,
            "hi there",
            &BTreeSet::new(),
        ))
        .text;
        assert!(off_row.contains("[+] hi there"));
        assert!(!off_row.contains("type your own answer"));
    }

    #[test]
    fn exit_command_routes_as_exit_event() {
        assert_eq!(
            enter_key_event_for_value("/exit", &std::collections::HashMap::new()),
            Some(InputEvent::Exit)
        );
        assert_eq!(
            enter_key_event_for_value("/quit", &std::collections::HashMap::new()),
            Some(InputEvent::Exit)
        );
    }

    #[test]
    fn empty_input_returns_none() {
        assert_eq!(
            enter_key_event_for_value("", &std::collections::HashMap::new()),
            None
        );
        assert_eq!(
            enter_key_event_for_value("   ", &std::collections::HashMap::new()),
            None
        );
    }

    #[test]
    fn slash_commands_route_as_submit() {
        assert_eq!(
            enter_key_event_for_value("/status", &std::collections::HashMap::new()),
            Some(InputEvent::Submit {
                text: "/status".to_string(),
                display: "/status".to_string(),
                pasted: Vec::new(),
            })
        );
        assert_eq!(
            enter_key_event_for_value("/cost", &std::collections::HashMap::new()),
            Some(InputEvent::Submit {
                text: "/cost".to_string(),
                display: "/cost".to_string(),
                pasted: Vec::new(),
            })
        );
    }

    #[test]
    fn suggest_slash_commands_finds_version_prefix() {
        let suggestions = suggest_slash_commands("/ver", 10);
        assert!(
            suggestions.contains(&"/version".to_string()),
            "expected /version in suggestions for /ver, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_slash_commands_finds_help_prefix() {
        let suggestions = suggest_slash_commands("/he", 10);
        assert!(
            suggestions.contains(&"/help".to_string()),
            "expected /help in suggestions for /he, got: {suggestions:?}"
        );
    }

    #[test]
    fn suggest_slash_commands_no_false_positives_for_unrelated_prefix() {
        let suggestions = suggest_slash_commands("/ver", 10);
        // /ver prefix should NOT match unrelated commands like /cost
        assert!(
            !suggestions.contains(&"/cost".to_string()),
            "/cost should not appear in suggestions for /ver, got: {suggestions:?}"
        );
    }

    #[test]
    fn paste_placeholder_single_line_has_no_line_count() {
        let p = format_paste_placeholder(1, "hello world");
        assert_eq!(p, "[Pasted text #1]");
    }

    #[test]
    fn paste_placeholder_multi_line_includes_line_count() {
        let p = format_paste_placeholder(1, "line one\nline two\nline three");
        assert_eq!(p, "[Pasted text #1 +2 lines]");
    }

    #[test]
    fn apply_paste_short_single_line_inserts_literally() {
        let mut store = std::collections::HashMap::new();
        let mut id = 1u32;
        let out = apply_paste_to_buffer("hi ", "there", &mut id, &mut store);
        assert_eq!(out, "hi there");
        assert!(store.is_empty(), "short paste is literal, not stored");
        assert_eq!(id, 1, "no id consumed");
    }

    #[test]
    fn apply_paste_line_count_boundary() {
        for (pasted, expected, next_id) in [
            ("l1\nl2", "l1\nl2", 1),
            ("l1\nl2\nl3", "[Pasted text #1 +2 lines]", 2),
        ] {
            let mut store = std::collections::HashMap::new();
            let mut id = 1;
            let out = apply_paste_to_buffer("", pasted, &mut id, &mut store);
            assert_eq!(out, expected);
            assert_eq!(id, next_id);
            assert_eq!(store.is_empty(), next_id == 1);
            assert_eq!(expand_paste_placeholders(&out, &store).0, pasted);
        }
    }

    #[test]
    fn apply_paste_multi_line_collapses_to_placeholder_and_expands() {
        let mut store = std::collections::HashMap::new();
        let mut id = 1u32;
        // >2 newlines crosses PASTE_PLACEHOLDER_MAX_LINES → placeholder.
        let pasted = "l1\nl2\nl3\nl4";
        let out = apply_paste_to_buffer("start ", pasted, &mut id, &mut store);
        assert_eq!(out, "start [Pasted text #1 +3 lines]");
        assert_eq!(id, 2, "id consumed");
        // Round-trips back to the real text at submit time.
        assert_eq!(
            expand_paste_placeholders(&out, &store).0,
            format!("start {pasted}")
        );
    }

    #[test]
    fn expand_paste_placeholders_restores_real_text() {
        let mut store = std::collections::HashMap::new();
        store.insert(1u32, "line one\nline two".to_string());
        let input = "before [Pasted text #1 +1 lines] after";
        let expanded = expand_paste_placeholders(input, &store).0;
        assert_eq!(expanded, "before line one\nline two after");
    }

    #[test]
    fn expand_paste_placeholders_noop_when_no_store() {
        let store = std::collections::HashMap::new();
        let input = "no placeholders here";
        assert_eq!(expand_paste_placeholders(input, &store).0, input);
    }

    #[test]
    fn expand_paste_placeholders_single_line_variant() {
        let mut store = std::collections::HashMap::new();
        store.insert(3u32, "hello".to_string());
        let input = "[Pasted text #3]";
        assert_eq!(expand_paste_placeholders(input, &store).0, "hello");
    }
}
