//! The terminal renderer for the engine↔renderer seam: it consumes
//! [`engine_events::EngineEvent`]s from an `EngineHandle` and draws them (the
//! markdown/ANSI stream, the • glyph margin, the spinner's byte counter +
//! "Reasoning…" cue, and tool call/result lines). This is the render *half* of
//! the old `CliStreamState`, now cleanly separated: the engine produces events,
//! this draws them, and nothing engine-side renders.
//!
//! `render` returns a [`RenderOutcome`] so the REPL loop knows when the engine
//! is blocked on a permission / question answer (which the loop collects and
//! sends back as an `EngineCommand`) and when the turn is finished.

use std::collections::HashSet;

use engine_events::{
    EngineEvent, HookProgressEvent, PermissionRequest, QuestionPromptRequest, RequestId,
    RetryEvent, ToolProgressEvent,
};

use crate::cli::format::{
    format_auto_compaction_notice, format_compaction_notice, format_tool_result_for_view,
    receipt::Exploration, ToolResultView,
};
use crate::render::styled_text::StyledText;
use crate::render::{
    layout_policy::{HistoryPart, LayoutPolicy},
    query_terminal_width, theme, MarkdownStreamState, ResponseGlyphState, SpinnerRef,
    TerminalRenderer, TextRole, DIM, RESET,
};
use crate::repl_ui::prose_preview::{
    PreviewDelta, PreviewPosition, PreviewUpdate, MAX_SOURCE_BYTES,
};
use crate::repl_ui::OutputSender;

/// What the caller (the REPL event loop) should do after an event is rendered.
pub(crate) enum RenderOutcome {
    /// Keep pulling events.
    Continue,
    /// The engine is blocked on a permission decision; collect it and send an
    /// [`engine_events::EngineCommand::PermissionAnswer`] with this id.
    NeedPermission {
        id: RequestId,
        request: PermissionRequest,
    },
    /// The engine is blocked on a structured question; collect answers and send
    /// an [`engine_events::EngineCommand::QuestionAnswer`] with this id.
    NeedQuestion {
        id: RequestId,
        request: QuestionPromptRequest,
    },
    /// The turn finished (completed or errored); stop pulling for this turn.
    Done,
}

/// Stateful terminal renderer for one turn's event stream.
pub(crate) struct EngineEventRenderer {
    markdown: MarkdownStreamState,
    /// Buffers thinking deltas until a line is complete so reasoning is emitted
    /// one dim line at a time, not one `\x1b[2m…\x1b[0m` pair per streamed delta
    /// (the fragmentation bug). Kept separate from `markdown` because thinking is
    /// shown as raw dim prose, deliberately not run through the answer's markdown
    /// renderer (its ANSI resets would cancel the dim, and its parser state must
    /// not interleave with the answer across the block boundary).
    thinking_pending: String,
    renderer: TerminalRenderer,
    glyph: ResponseGlyphState,
    layout: LayoutPolicy,
    block: Option<OutputBlock>,
    spinner: Option<SpinnerRef>,
    output_writer: Option<OutputSender>,
    tool_result_view: ToolResultView,
    /// Collect one event's history writes for a single history/preview handoff.
    preview_output: Option<Vec<HistoryPart>>,
    /// Keep everything drawn, for [`replay`]: a saved transcript goes through
    /// this same renderer instead of a second one.
    capture: Option<String>,
    /// `true` while inside a thinking block, so the "Reasoning…" spinner cue is
    /// raised once and lowered when real content resumes.
    thinking_active: bool,
    /// `true` once this thinking block has written text to the terminal, so
    /// leaving the block can close it off. Distinct from `thinking_active`:
    /// a block that produced only empty deltas needs no separator.
    thinking_printed: bool,
    /// Tool-call arguments remembered from `ToolCall` and paired with the
    /// matching `ToolResult`, so the completed card can show what was requested
    /// — the result payload does not echo command/path/strings. Shared type
    /// with session replay ([`crate::cli::format::ToolInputRegistry`]).
    tool_inputs: crate::cli::format::ToolInputRegistry,
    exploration: Exploration,
    /// Whether the latest progress summary occupies the live status row.
    activity_visible: bool,
    /// Final progress and TurnComplete can carry the same run's report.
    compaction_runs: HashSet<String>,
}

/// Consecutive chunks of prose/reasoning/activity belong to the same block.
/// Each completed tool result and notice starts an independent block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputBlock {
    Assistant,
    Reasoning,
    Activity,
    Tool,
    Exploration,
    Notice,
}

impl EngineEventRenderer {
    pub(crate) fn new(
        spinner: Option<SpinnerRef>,
        output_writer: Option<OutputSender>,
        tool_result_view: ToolResultView,
    ) -> Self {
        let is_preview_enabled = output_writer.is_some();
        Self {
            markdown: MarkdownStreamState::default(),
            thinking_pending: String::new(),
            renderer: TerminalRenderer::new(),
            glyph: ResponseGlyphState::new(query_terminal_width()),
            layout: LayoutPolicy::default(),
            block: None,
            spinner,
            output_writer,
            tool_result_view,
            preview_output: is_preview_enabled.then(Vec::new),
            capture: None,
            thinking_active: false,
            thinking_printed: false,
            tool_inputs: crate::cli::format::ToolInputRegistry::default(),
            exploration: Exploration::default(),
            activity_visible: false,
            compaction_runs: HashSet::new(),
        }
    }

    fn apply_response(&mut self, text: &StyledText) -> String {
        self.glyph.set_width(query_terminal_width());
        self.glyph.apply(text)
    }

    fn write_history(&mut self, part: HistoryPart) {
        self.clear_activity();
        if let Some(capture) = self.capture.as_mut() {
            self.layout.write(part, |text| capture.push_str(text));
        } else if let Some(output) = self.preview_output.as_mut() {
            output.push(part);
        } else {
            let mut output = String::new();
            self.layout.write(part, |text| output.push_str(text));
            if !output.is_empty() {
                let _ = crate::render::output::write_stdout(&output);
            }
        }
    }

    fn finish_exploration(&mut self) {
        if self.block == Some(OutputBlock::Exploration) {
            if let Some(summary) = self.exploration.finish() {
                self.write_history(HistoryPart::Stream {
                    text: format!("{summary}\n"),
                    starts_block: false,
                });
            }
            self.block = None;
        }
    }

    #[inline]
    fn start_block(&mut self, block: OutputBlock) -> bool {
        if block != OutputBlock::Exploration {
            self.finish_exploration();
        }
        let starts_block =
            self.block != Some(block) || matches!(block, OutputBlock::Tool | OutputBlock::Notice);
        if starts_block {
            self.glyph.visible_col = 0;
        }
        self.block = Some(block);
        starts_block
    }

    fn write_response(&mut self, text: &StyledText, block: OutputBlock) {
        if !text.text.is_empty() {
            let starts_block = self.start_block(block);
            let text = self.apply_response(text);
            self.write_history(HistoryPart::Stream { text, starts_block });
        }
    }

    fn write_block(&mut self, text: &str, block: OutputBlock) {
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            // Asynchronous tool/hook/notice events can arrive inside a text
            // block. They do not end the provider's Markdown or reasoning.
            self.pause_spinner();
            let starts_block = self.start_block(block);
            self.write_history(HistoryPart::Stream {
                text: format!("{text}\n"),
                starts_block,
            });
        }
    }

    /// A renderer that keeps what it draws, for [`replay`].
    fn capturing(view: ToolResultView) -> Self {
        let mut renderer = Self::new(None, None, view);
        renderer.capture = Some(String::new());
        renderer
    }

    /// Live, a plan's review document is drawn when its dialog opens, before
    /// the result card. Replay draws it at the same point, from the arguments
    /// the call was made with.
    fn plan_document(&mut self, id: &str, name: &str, result: &str) {
        if crate::cli::format::ToolKind::from_name(name)
            != Some(crate::cli::format::ToolKind::WritePlan)
        {
            return;
        }
        let input = self.tool_inputs.peek(id);
        if let Some(document) = crate::cli::format::replay_plan_document(
            &input,
            result,
            &self.renderer,
            query_terminal_width(),
        ) {
            self.write_block(&document, OutputBlock::Notice);
        }
    }

    /// A committed input, drawn the same way live and on replay.
    fn commit_input(&mut self, input: &engine_events::InputEcho) {
        let echo = crate::cli::received::echo(input, query_terminal_width(), &self.renderer);
        self.write_block(&echo, OutputBlock::Notice);
    }

    /// A prompt saved before its echo was recorded: its text, with any peer
    /// messages in it framed.
    fn saved_prompt(&mut self, text: &str) {
        let echo =
            crate::cli::received::render_prompt(text, query_terminal_width(), &self.renderer);
        self.write_block(&echo, OutputBlock::Notice);
    }

    fn finish_turn(&mut self) {
        self.finish_response();
        self.finish_exploration();
        self.write_history(HistoryPart::Finish);
    }

    /// Close buffered content at a provider content boundary or turn end.
    /// Asynchronous UI events leave the stream's parser context intact.
    fn finish_response(&mut self) {
        self.end_thinking();
        self.flush_markdown();
    }

    fn flush_markdown(&mut self) {
        if let Some(rendered) = self.markdown.flush(&self.renderer) {
            self.pause_spinner();
            self.write_response(&rendered, OutputBlock::Assistant);
        }
    }

    fn clear_activity(&mut self) {
        if self.activity_visible {
            if let Some(writer) = &self.output_writer {
                writer.tool_progress(None);
            }
            self.activity_visible = false;
        }
    }

    fn render_tool_progress(&mut self, progress: &ToolProgressEvent) {
        let text = format_tool_progress(progress);
        if let Some(writer) = &self.output_writer {
            writer.tool_progress(Some(text));
            self.activity_visible = true;
        } else {
            // Without an interactive live region, retain a bounded log line.
            let text = crate::render::text_layout::truncate_to_width(&text, query_terminal_width());
            self.write_block(
                &format!("  {DIM}\u{27f3} {text}{RESET}"),
                OutputBlock::Activity,
            );
        }
        self.resume_spinner();
    }

    fn pause_spinner(&self) {
        if let Some(s) = &self.spinner {
            s.pause();
        }
    }

    fn resume_spinner(&self) {
        if let Some(s) = &self.spinner {
            s.resume();
        }
    }

    /// Show that the transport is retrying a failed request.
    ///
    /// The line is unconditional. A status-line phase alone would be invisible
    /// on the paths that have no phase to set — `--print` holds a spinner
    /// whose `phase` is `None` — and "the
    /// indicator exists but not where you are looking" is how this stopped
    /// being visible in the first place. Where a phase IS available (iocraft)
    /// it is set too, so a long backoff also reads on the live status line
    /// rather than only in scrollback.
    fn render_retry(&mut self, event: &RetryEvent) {
        match event {
            RetryEvent::Waiting {
                attempt,
                max_retries,
                reason,
            } => {
                self.write_block(
                    &format!(
                        "{DIM}  \u{27f3} retry {attempt}/{max_retries} \u{2014} {reason}{RESET}"
                    ),
                    OutputBlock::Activity,
                );
                self.resume_spinner();
                if let Some(spinner) = &self.spinner {
                    spinner.set_retry(*attempt, *max_retries, reason);
                }
            }
            RetryEvent::Resumed => {
                if let Some(spinner) = &self.spinner {
                    spinner.set_thinking(false);
                }
            }
        }
    }

    /// Emit buffered thinking text up to the last complete line, one dim line
    /// at a time, leaving any trailing partial line in `thinking_pending` for
    /// the next delta (or the `end_thinking` flush). Dimming per line — rather
    /// than per delta — is what collapses the stream of `\x1b[2m…\x1b[0m`
    /// fragments into clean, copy-safe reasoning lines while staying live.
    fn flush_thinking_lines(&mut self) {
        while let Some(newline) = self.thinking_pending.find('\n') {
            let line: String = self.thinking_pending.drain(..=newline).collect();
            let rendered = crate::cli::format::reasoning::line(&line);
            self.write_response(&rendered, OutputBlock::Reasoning);
        }
    }

    fn begin_thinking(&mut self) {
        if !self.thinking_active {
            self.flush_markdown();
            self.thinking_active = true;
            if let Some(s) = &self.spinner {
                s.set_thinking(true);
            }
        }
    }

    /// Leave the thinking state (lower the "Reasoning…" cue) when real content
    /// resumes after a thinking block.
    fn end_thinking(&mut self) {
        if self.thinking_active {
            self.thinking_active = false;
            if let Some(s) = &self.spinner {
                s.set_thinking(false);
            }
        }
        if self.thinking_printed {
            self.thinking_printed = false;
            // Emit any trailing partial line (a block that ended without a final
            // newline) before closing, so the last reasoning sentence is not
            // dropped. `flush_thinking_lines` only emits up to the last newline;
            // the remainder lives in `thinking_pending` until here.
            if !self.thinking_pending.is_empty() {
                let rendered = crate::cli::format::reasoning::line(&self.thinking_pending);
                self.thinking_pending.clear();
                self.write_response(&rendered, OutputBlock::Reasoning);
            }
            self.glyph.end_reasoning();
            // Close partial lines before a legacy spinner pause clears its
            // current row. The next block's edge supplies the blank row.
            self.write_history(HistoryPart::Finish);
            self.glyph.visible_col = 0;
        }
    }

    pub(crate) fn render(&mut self, event: EngineEvent) -> RenderOutcome {
        if self.preview_output.is_none() {
            return self.render_event(event);
        }
        let delta = match &event {
            EngineEvent::TextDelta { text, .. } if !text.is_empty() => {
                Some(PreviewDelta::from_source(text))
            }
            _ => None,
        };
        // Asynchronous output leaves the provider's Markdown state intact.
        // Publish its history together with the repositioned mutable preview.
        let outcome = self.render_event(event);
        self.publish_preview(delta);
        outcome
    }

    fn publish_preview(&mut self, delta: Option<PreviewDelta>) {
        let output = self.preview_output.as_mut().expect("preview enabled");
        if output.is_empty() && delta.is_none() {
            return;
        }
        let committed = std::mem::take(output);
        let is_new_block = self.block != Some(OutputBlock::Assistant);
        let position = PreviewPosition {
            response: self.glyph.position(is_new_block),
            starts_block: is_new_block,
        };
        let preview = if self.markdown.pending_source().is_empty() {
            PreviewUpdate::Clear
        } else if committed.is_empty() {
            PreviewUpdate::Append {
                delta: delta.unwrap_or_else(|| PreviewDelta::Text(String::new())),
                position,
            }
        } else if delta.is_none() {
            PreviewUpdate::Reposition(position)
        } else {
            let source = self.markdown.pending_source();
            let is_frozen = source.len() > MAX_SOURCE_BYTES;
            PreviewUpdate::Reset {
                source: if is_frozen {
                    String::new()
                } else {
                    source.to_string()
                },
                position,
                is_frozen,
            }
        };
        if let Some(writer) = &self.output_writer {
            writer.transcript_update(committed, preview);
        }
    }

    fn render_event(&mut self, event: EngineEvent) -> RenderOutcome {
        if matches!(
            &event,
            EngineEvent::QuestionRequest { .. }
                | EngineEvent::PermissionRequest { .. }
                | EngineEvent::TextDelta { .. }
                | EngineEvent::ThinkingDelta { .. }
        ) {
            self.finish_exploration();
        }
        match event {
            EngineEvent::ResponseBlockStarted { thinking } => {
                if thinking {
                    self.begin_thinking();
                } else {
                    self.end_thinking();
                }
                RenderOutcome::Continue
            }
            EngineEvent::TextDelta { text, .. } => {
                self.end_thinking();
                if !text.is_empty() {
                    if let Some(s) = &self.spinner {
                        s.add_response_bytes(u32::try_from(text.len()).unwrap_or(u32::MAX));
                    }
                    if let Some(rendered) = self.markdown.push(&self.renderer, &text) {
                        self.pause_spinner();
                        self.write_response(&rendered, OutputBlock::Assistant);
                    }
                }
                RenderOutcome::Continue
            }
            EngineEvent::ThinkingDelta { text } => {
                if let Some(s) = &self.spinner {
                    s.add_response_bytes(u32::try_from(text.len()).unwrap_or(u32::MAX));
                }
                self.begin_thinking();
                // Surface the reasoning instead of dropping it. Extended
                // thinking is billed either way, and these deltas only arrive
                // when the `thinking` setting is on (with it off the request
                // carries no thinking parameter at all), so the single setting
                // means both "spend the tokens" and "show what they bought" —
                // paying for reasoning and then hiding it is the one
                // combination with no argument for it.
                //
                // Not fed through `self.markdown`: thinking is prose the model
                // wrote for itself, and interleaving it with the answer's
                // markdown stream would corrupt that parser's state across the
                // block boundary.
                if !text.is_empty() {
                    if !self.thinking_printed {
                        // Pause (and write the header) exactly once per block,
                        // not once per delta. `SpinnerRef::pause` emits a
                        // carriage return + erase-line to clear its own row;
                        // per-delta that lands mid-line and wipes the thinking
                        // text already drawn on it. `TextDelta` can afford to
                        // pause every delta only because it writes at markdown
                        // block boundaries, so its erase always lands at column
                        // 0. Reasoning is written at line boundaries and has the
                        // same protection.
                        self.pause_spinner();
                        self.glyph.begin_reasoning();
                        self.thinking_printed = true;
                    }
                    self.thinking_pending.push_str(&text);
                    self.flush_thinking_lines();
                }
                RenderOutcome::Continue
            }
            EngineEvent::ToolCall { id, name: _, input } => {
                self.finish_response();
                // Remember the arguments so the completed card can show what was
                // requested — the ToolResult event/payload does not echo the
                // command (bash) or the path/strings (edit), they live only in
                // the call's input.
                self.tool_inputs.remember(&id, &input);
                self.pause_spinner();
                // No card is committed here. `Running` (amber) is a live,
                // self-clearing status that belongs only to the iocraft staging
                // overlay; scrollback is durable and carries one completed card
                // or panel receipt on `ToolResult` below. Committing a `Running`
                // header here froze an amber "in-flight" card permanently above
                // the real result. The
                // in-flight cue is the spinner and the live progress summary.
                //
                // The glyph reset still runs: the tool line reset column 0, so
                // the next assistant text starts a fresh •-margined block.
                self.glyph.visible_col = 0;
                self.resume_spinner();
                RenderOutcome::Continue
            }
            EngineEvent::ToolStarted { id, input, .. } => {
                self.tool_inputs.remember(&id, &input);
                self.resume_spinner();
                RenderOutcome::Continue
            }
            EngineEvent::ToolResult {
                id,
                name,
                output,
                is_error,
            ..
            } => {
                let input = self.tool_inputs.take(&id);
                // Footer advice is rendered once in its slot; traces and
                // headless/ACP tool results retain the complete tool record.
                if !is_error && name == "set_tip" && self.output_writer.is_some() {
                    self.resume_spinner();
                    return RenderOutcome::Continue;
                }
                let receipt = format_tool_result_for_view(&name, &input, &output, is_error, self.tool_result_view);
                let block = if let Some(step) = receipt.exploration {
                    self.exploration.record(step);
                    OutputBlock::Exploration
                } else { OutputBlock::Tool };
                self.write_block(&receipt.text, block);
                self.resume_spinner();
                RenderOutcome::Continue
            }
            EngineEvent::ToolProgress(progress) => {
                self.render_tool_progress(&progress);
                RenderOutcome::Continue
            }
            EngineEvent::HookProgress(ev) => {
                // Same pause/write/resume as every other event: writing through
                // `write_history` keeps this on stdout, behind the same lock the
                // spinner uses, so a hook line can no longer be torn in half
                // by a spinner frame.
                self.write_block(&format_hook_progress(&ev), OutputBlock::Activity);
                self.resume_spinner();
                RenderOutcome::Continue
            }
            EngineEvent::Retry(ev) => {
                self.render_retry(&ev);
                RenderOutcome::Continue
            }
            EngineEvent::InputCommitted(input) => {
                self.finish_response();
                self.commit_input(&input.echo());
                self.resume_spinner();
                RenderOutcome::Continue
            }
            EngineEvent::InputDeferred(_) | EngineEvent::InteractionDeliveryReturned(_) => RenderOutcome::Continue,
            EngineEvent::Notice { text } => {
                if !text.is_empty() {
                    self.write_block(&text, OutputBlock::Notice);
                    self.resume_spinner();
                }
                RenderOutcome::Continue
            }
            EngineEvent::Error { message } | EngineEvent::TurnFailed { message, .. } | EngineEvent::PromptRejected { message, .. } => {
                // Flush any partial assistant text first, then surface the error.
                // `end_thinking` first so a turn that failed while still
                // reasoning closes its dim block rather than letting the error
                // line inherit the dim attribute.
                self.finish_response();
                self.write_block(&theme().style(TextRole::Error).apply(&message).to_string(), OutputBlock::Notice);
                self.finish_turn();
                RenderOutcome::Done
            }
            EngineEvent::Compaction(progress) => {
                // Successful/cancelled manual management returns the complete
                // report, with removed/kept message counts, as its response.
                // Failed management has no response, so render its report here.
                if progress.trigger == "manual" && progress.status != engine_events::CompactionStatus::Failed {
                    return RenderOutcome::Continue;
                }
                if let Some(report) = progress.report {
                    if self.compaction_runs.insert(report.run_id.clone()) {
                        self.finish_response();
                        let text = if progress.trigger == "manual" {
                            commands::reports::format_compaction_report(&report)
                        } else {
                            format_compaction_notice(&report)
                        };
                        self.write_block(&text, OutputBlock::Notice);
                        self.resume_spinner();
                    }
                }
                RenderOutcome::Continue
            }
            EngineEvent::TurnComplete(complete) => {
                self.finish_response();
                if let Some(event) = complete.auto_compaction {
                    if let Some(report) = event.report {
                        if self.compaction_runs.insert(report.run_id.clone()) {
                            self.write_block(&format_compaction_notice(&report), OutputBlock::Notice);
                        }
                    } else {
                        self.write_block(&format_auto_compaction_notice(event.removed_message_count), OutputBlock::Notice);
                    }
                }
                // A turn can end on a thinking block (the model reasoned and
                // then produced no text, e.g. it was interrupted): close it so
                // the next prompt is not written into an open dim run.
                self.finish_turn();
                RenderOutcome::Done
            }
            EngineEvent::MessageComplete => {
                self.finish_response();
                if self.block != Some(OutputBlock::Exploration) {
                    self.block = None;
                }
                RenderOutcome::Continue
            }
            EngineEvent::PermissionRequest { id, request } => RenderOutcome::NeedPermission { id, request },
            EngineEvent::QuestionRequest { id, request } => RenderOutcome::NeedQuestion { id, request },
            // No transcript output: the REPL event bridge projects lifecycle
            // into live chrome; deltas above update response progress and phase.
            EngineEvent::PermissionDenied { .. }
            | EngineEvent::KnowledgeSegments(_) | EngineEvent::ManagedMcpUpdate { .. } | EngineEvent::ManagedMcpRequest { .. } | EngineEvent::HostContextRequest { .. }
            | EngineEvent::TurnStarted { .. }
            | EngineEvent::SessionDisplay(_)
            | EngineEvent::State(_)
            | EngineEvent::SessionChanged { .. }
            | EngineEvent::Attention(_)
            | EngineEvent::AgentDirectory(_)
            | EngineEvent::InputState(_)
            | EngineEvent::PromptAccepted { .. }
            | EngineEvent::InteractionResolved { .. }
            | EngineEvent::Interactions(_)
            | EngineEvent::InteractionInput(_)
            | EngineEvent::InteractionError { .. }
            | EngineEvent::ModelResolved { .. }
            | EngineEvent::Usage(_)
            | EngineEvent::PromptCache(_)
            | EngineEvent::AutoCompaction(_)
            | EngineEvent::ModelChanged { .. }
            | EngineEvent::PermissionModeChanged { .. }
            // Background completions are scheduled by the REPL event bridge.
            | EngineEvent::SubagentCompletionReady(_)
            | EngineEvent::ContextCommitted(_)
            | EngineEvent::CommandResult { .. }
            | EngineEvent::CompletionRequest { .. }
            | EngineEvent::CompletionIdle
            | EngineEvent::Subagent(_)
            | EngineEvent::BackgroundTask(_)
            | EngineEvent::BackgroundTaskError { .. } => RenderOutcome::Continue,
        }
    }
}

impl Drop for EngineEventRenderer {
    fn drop(&mut self) {
        // Cancellation can drop the consumer before TurnComplete is received.
        // Preserve the visible partial response and clear it in the same batch.
        if self.preview_output.is_some() && !self.markdown.pending_source().is_empty() {
            self.end_thinking();
            self.flush_markdown();
            self.write_history(HistoryPart::Finish);
            self.publish_preview(None);
        }
    }
}

/// Format a live tool-progress event for the terminal. This is the render half
/// of the CLI `ToolExecutor`'s old `make_bash_progress_callback` /
/// `make_mcp_progress_callback`: the executor now reports structured data
/// (`ToolProgressEvent`) and the ANSI/glyph formatting lives here, above the
/// seam. External output is text, never terminal cursor or screen control.
fn format_progress_kilobytes(bytes: usize) -> String {
    let scaled = (bytes as u128) * 10;
    let mut tenths = scaled / 1024;
    let remainder = scaled % 1024;
    // Match decimal formatting's ties-to-even rule without a lossy float cast.
    if remainder > 512 || (remainder == 512 && !tenths.is_multiple_of(2)) {
        tenths += 1;
    }
    format!("{}.{} KB", tenths / 10, tenths % 10)
}

fn format_tool_progress(progress: &ToolProgressEvent) -> String {
    use crate::render::text_layout::single_line as summary;
    match progress {
        ToolProgressEvent::Bash {
            last_line,
            total_lines,
            total_bytes,
        } => {
            let bytes_display = if *total_bytes >= 1024 {
                format_progress_kilobytes(*total_bytes)
            } else {
                format!("{total_bytes} B")
            };
            format!(
                "{} ({total_lines} lines, {bytes_display})",
                summary(last_line)
            )
        }
        ToolProgressEvent::Mcp {
            message,
            progress,
            total,
        } => {
            let status = match total {
                Some(total) if *total > 0.0 => {
                    let pct = (progress / total * 100.0).min(100.0);
                    format!(" ({pct:.0}%)")
                }
                _ => String::new(),
            };
            if let Some(msg) = message {
                format!("{}{status}", summary(msg))
            } else {
                format!("progress: {progress:.0}{status}")
            }
        }
    }
}

/// Format one live plugin-hook progress event for the terminal.
///
/// A pure formatter, deliberately: these lines used to go straight to stderr
/// via `eprintln!` while the turn spinner was painting stdout. Rust gives
/// stdout and stderr separate locks, so the two writes could interleave
/// mid-line and the terminal showed a torn line — the spinner's frame with the
/// tail of a hook line grafted onto it:
///
/// ```text
/// [hook PreToolUse] bash: echo hook-observed
/// ⠙ 🦀 Working... [claude-sonnet-4-6] (0.4s)           ] bash: echo hook-observed
/// ```
///
/// Every other event in this renderer already goes through `write_history`, which
/// writes to `io::stdout()` and so shares the spinner's lock; hook progress was
/// the one exception, and the only one that tore. Returning a `String` lets the
/// caller emit it the same way as the rest.
///
/// The text is kept byte-identical to the pre-seam output (`[hook <event>]
/// <tool>: <cmd>` lines, with `(SudoCode plugin <id>)` attribution) for PTY
/// parity.
fn format_hook_progress(event: &HookProgressEvent) -> String {
    // Format SudoCode plugin attribution once; each outcome line includes it so
    // the user sees *who* ran the hook in addition to *what* happened.
    fn attribution(plugin_source: Option<&str>) -> String {
        match plugin_source {
            Some(plugin_id) => format!(" (SudoCode plugin {plugin_id})"),
            None => String::new(),
        }
    }
    let (label, event, tool_name, command, plugin_source) = match event {
        HookProgressEvent::Started {
            event,
            tool_name,
            command,
            plugin_source,
        } => ("hook", event, tool_name, command, plugin_source),
        HookProgressEvent::Completed {
            event,
            tool_name,
            command,
            plugin_source,
        } => ("hook done", event, tool_name, command, plugin_source),
        HookProgressEvent::Denied {
            event,
            tool_name,
            command,
            plugin_source,
        } => ("hook DENIED", event, tool_name, command, plugin_source),
        HookProgressEvent::Failed {
            event,
            tool_name,
            command,
            plugin_source,
        } => ("hook FAILED", event, tool_name, command, plugin_source),
        HookProgressEvent::Cancelled {
            event,
            tool_name,
            command,
            plugin_source,
        } => ("hook cancelled", event, tool_name, command, plugin_source),
    };
    format!(
        "[{label} {event_name}] {tool_name}: {command}{attr}",
        event_name = event.as_str(),
        attr = attribution(plugin_source.as_deref())
    )
}

/// Scrollback for a saved transcript, drawn by the renderer a live turn uses:
/// each message becomes the events that turn produced, and each user turn gets
/// a fresh renderer, as it does live. Replay therefore cannot drift from what
/// was shown before a restart.
pub(crate) fn replay(messages: &[runtime::ConversationMessage], view: ToolResultView) -> String {
    use runtime::{ContentBlock, MessageRole};

    let mut output = String::new();
    let mut turn: Option<EngineEventRenderer> = None;
    let finish = |turn: Option<EngineEventRenderer>, output: &mut String| {
        if let Some(mut renderer) = turn {
            renderer.finish_turn();
            LayoutPolicy::append_block(output, &renderer.capture.take().unwrap_or_default());
        }
    };
    for message in messages {
        if message.is_unanswered_turn_boundary() {
            continue;
        }
        match message.role {
            MessageRole::User => {
                let text = crate::cli::format::text_from_blocks(&message.blocks);
                if message.inputs.is_empty() && text.is_empty() {
                    continue;
                }
                finish(turn.take(), &mut output);
                let mut renderer = EngineEventRenderer::capturing(view);
                if message.inputs.is_empty() {
                    renderer.saved_prompt(&text);
                }
                for input in &message.inputs {
                    renderer.commit_input(input);
                }
                turn = Some(renderer);
            }
            MessageRole::Assistant => {
                let renderer = turn.get_or_insert_with(|| EngineEventRenderer::capturing(view));
                for block in &message.blocks {
                    let event = match block {
                        ContentBlock::Thinking { thinking, .. } => EngineEvent::ThinkingDelta {
                            text: thinking.clone(),
                        },
                        ContentBlock::Text { text } => EngineEvent::TextDelta {
                            text: text.clone(),
                            origin: None,
                        },
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => EngineEvent::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        },
                        _ => continue,
                    };
                    renderer.render_event(event);
                }
                renderer.render_event(EngineEvent::MessageComplete);
            }
            MessageRole::Tool => {
                let renderer = turn.get_or_insert_with(|| EngineEventRenderer::capturing(view));
                for block in &message.blocks {
                    let ContentBlock::ToolResult {
                        tool_use_id,
                        tool_name,
                        output: result,
                        is_error,
                    } = block
                    else {
                        continue;
                    };
                    renderer.plan_document(tool_use_id, tool_name, result);
                    renderer.render_event(EngineEvent::ToolResult {
                        assistant_message_id: None,
                        id: tool_use_id.clone(),
                        name: tool_name.clone(),
                        output: result.clone(),
                        is_error: *is_error,
                    });
                }
            }
            MessageRole::System => {}
        }
    }
    finish(turn, &mut output);
    output
}

#[cfg(test)]
mod tests {
    use super::format_hook_progress;
    use engine_events::HookProgressEvent;
    use runtime::HookEvent;

    /// The five outcome lines, byte-for-byte. These strings are a terminal
    /// contract the PTY tests match on, so a reworded label is a breaking
    /// change and should fail here rather than in a flaky screen scrape.
    #[test]
    fn every_outcome_renders_its_documented_line() {
        let cases = [
            (
                HookProgressEvent::Started {
                    event: HookEvent::PreToolUse,
                    tool_name: "bash".to_string(),
                    command: "echo hook-observed".to_string(),
                    plugin_source: None,
                },
                "[hook PreToolUse] bash: echo hook-observed",
            ),
            (
                HookProgressEvent::Completed {
                    event: HookEvent::PreToolUse,
                    tool_name: "bash".to_string(),
                    command: "echo hook-observed".to_string(),
                    plugin_source: None,
                },
                "[hook done PreToolUse] bash: echo hook-observed",
            ),
            (
                HookProgressEvent::Denied {
                    event: HookEvent::PreToolUse,
                    tool_name: "bash".to_string(),
                    command: "echo nope".to_string(),
                    plugin_source: None,
                },
                "[hook DENIED PreToolUse] bash: echo nope",
            ),
            (
                HookProgressEvent::Failed {
                    event: HookEvent::PostToolUse,
                    tool_name: "bash".to_string(),
                    command: "echo boom".to_string(),
                    plugin_source: None,
                },
                "[hook FAILED PostToolUse] bash: echo boom",
            ),
            (
                HookProgressEvent::Cancelled {
                    event: HookEvent::PostToolUseFailure,
                    tool_name: "bash".to_string(),
                    command: "echo stop".to_string(),
                    plugin_source: None,
                },
                "[hook cancelled PostToolUseFailure] bash: echo stop",
            ),
        ];

        for (event, expected) in cases {
            assert_eq!(format_hook_progress(&event), expected);
        }
    }

    /// Plugin-contributed hooks name their plugin, so a user can tell which
    /// installed thing is gating (or slowing) their tool call.
    #[test]
    fn a_plugin_hook_is_attributed_to_its_plugin() {
        let event = HookProgressEvent::Started {
            event: HookEvent::PreToolUse,
            tool_name: "bash".to_string(),
            command: "echo hi".to_string(),
            plugin_source: Some("guardrails".to_string()),
        };
        assert_eq!(
            format_hook_progress(&event),
            "[hook PreToolUse] bash: echo hi (SudoCode plugin guardrails)"
        );
    }

    /// The formatter returns a line with no trailing newline: the caller adds
    /// it when writing through `write_history`. Returning it pre-terminated would
    /// double-space the terminal.
    #[test]
    fn the_formatted_line_carries_no_trailing_newline() {
        let event = HookProgressEvent::Completed {
            event: HookEvent::PreToolUse,
            tool_name: "bash".to_string(),
            command: "echo hi".to_string(),
            plugin_source: None,
        };
        let line = format_hook_progress(&event);
        assert!(!line.ends_with('\n'), "unexpected newline in {line:?}");
    }
}
