//! Durable REPL rows. A completed action is printed immediately. Only the
//! counters survive until the next visible block, never a pending transcript.
use std::{borrow::Cow, collections::HashSet, fmt::Write as _};

use super::{ansi_fg, display_width, plural, ToolCardContent, ToolKind, ToolStatus, DIM, RESET};
use crate::render::text_layout::{single_line, truncate_to_width};
use crate::render::{left_frame, ColorSupport};
use serde_json::Value;

pub(crate) struct Receipt {
    pub text: String,
    pub exploration: Option<Step>,
}

impl Receipt {
    pub(super) fn standalone(text: String) -> Self {
        Self {
            text,
            exploration: None,
        }
    }
}

pub(crate) enum Step {
    Read(String),
    Search(Option<u64>),
}

#[derive(Default)]
pub(crate) struct Exploration {
    files: HashSet<String>,
    reads: usize,
    searches: usize,
    matches: u64,
    counts_missing: bool,
}

impl Exploration {
    pub fn record(&mut self, step: Step) {
        match step {
            Step::Read(path) => {
                self.reads += 1;
                self.files.insert(path);
            }
            Step::Search(count) => {
                self.searches += 1;
                self.counts_missing |= count.is_none();
                self.matches = self.matches.saturating_add(count.unwrap_or_default());
            }
        }
    }

    pub fn finish(&mut self) -> Option<String> {
        let group = std::mem::take(self);
        if group.reads + group.searches < 2 {
            return None;
        }
        let mut parts = Vec::new();
        let files = group.files.len();
        if files != 0 {
            let count = plural(files, "file");
            if files < group.reads {
                parts.push(format!("{} reads of {count}", group.reads));
            } else {
                parts.push(format!("{count} read"));
            }
        }
        if group.searches != 0 {
            parts.push(plural(group.searches, "search"));
            if !group.counts_missing {
                parts.push(plural(group.matches, "match"));
            }
        }
        Some(format!(
            "  {DIM}{} · Ctrl+O details{RESET}",
            parts.join(" · ")
        ))
    }
}

pub(super) fn render(
    kind: Option<ToolKind>,
    content: &ToolCardContent,
    input: &Value,
    output: &Value,
    status: ToolStatus,
    width: usize,
    has_feedback: bool,
) -> Receipt {
    use ToolKind::{Bash, Edit, Glob, Grep, PowerShell, Read, Write};
    let shell = matches!(kind, Some(Bash | PowerShell));
    if !matches!(
        kind,
        Some(Read | Glob | Grep | Bash | PowerShell | Write | Edit)
    ) {
        return Receipt::standalone(super::render_tool_card_with_width(
            content, status, width, false,
        ));
    }
    let status = if shell && super::shell_status(output).is_some() {
        ToolStatus::Error
    } else if shell
        && status == ToolStatus::Ok
        && (output["backgroundTaskId"].is_string() || !output.is_object())
    {
        ToolStatus::Neutral
    } else {
        status
    };
    let exploration = if status == ToolStatus::Ok && !has_feedback {
        match kind {
            Some(Read) => {
                let path = super::read_path(input, output);
                (path != "?").then_some(Step::Read(path))
            }
            Some(Grep) => Some(Step::Search(output["numMatches"].as_u64())),
            Some(Glob) => Some(Step::Search(output["numFiles"].as_u64())),
            _ => None,
        }
    } else {
        None
    };
    let mut header = content.row_header();
    if !shell
        && output
            .as_str()
            .is_some_and(|s| s.starts_with("<persisted-output "))
    {
        let _ = write!(header.to_mut(), " {DIM}· saved output · Ctrl+O{RESET}");
    }
    let search = matches!(kind, Some(Grep | Glob)) && status == ToolStatus::Ok;
    if search
        && (output["truncated"] == true
            || output["appliedLimit"].is_number()
            || output["appliedOffset"].is_number())
    {
        let _ = write!(header.to_mut(), " {DIM}· windowed{RESET}");
    }
    // Stream only the filenames the tool actually returned. A search scope
    // cannot tell us which other files the backend opened.
    let files = output
        .get("filenames")
        .filter(|_| search)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(single_line);
    let evidence = content
        .command
        .iter()
        .chain(&content.body)
        .flat_map(|source| source.lines())
        .map(Cow::Borrowed);
    let mut lines = files.chain(evidence).peekable();
    let (marker, color) = status.style(false);
    // The compact mark takes two columns. Only pay for a width check if
    // there is no body to establish that the receipt needs a frame.
    let text = if lines.peek().is_none() && display_width(&header) <= left_frame::body_width(width)
    {
        format!("{RESET}{}{marker}{RESET} {header}{RESET}", ansi_fg(color))
    } else {
        if frame_has_mark() {
            header = Cow::Owned(format!("{marker} {header}"));
        }
        left_frame::render(
            &header,
            left_frame::HeaderLayout::Wrap,
            lines,
            width,
            color,
            left_frame::Tail::Closed,
        )
    };
    Receipt { text, exploration }
}

fn frame_has_mark() -> bool {
    ColorSupport::detect() == ColorSupport::NoColor
}

fn framed_title_width(width: usize) -> usize {
    left_frame::header_width(width).saturating_sub(if frame_has_mark() { 2 } else { 0 })
}

pub(super) fn shell_title(label: &str, input: &Value, width: usize) -> String {
    let tool = super::tool_label(label);
    if let Some(purpose) = super::text(input, "description") {
        // Leave space for the separator and tool name even in a framed title.
        let cols = framed_title_width(width).saturating_sub(3 + label.len());
        let purpose = truncate_to_width(&single_line(purpose.trim()), cols.max(1));
        format!("{purpose} {DIM}·{RESET} {tool}")
    } else {
        tool
    }
}

/// Fit the whole command beside its purpose or start a shell row. Never split
/// the highlighted preview at the last few cells of a long title.
pub(super) fn add_command(
    content: &mut ToolCardContent,
    title_end: usize,
    language: &str,
    input: &Value,
    width: usize,
) {
    let raw = super::text(input, "command").unwrap_or_default();
    let renderer = crate::render::TerminalRenderer::new();
    let mut lines = raw.lines();
    let head: Vec<_> = lines.by_ref().take(4).collect();
    if head.len() <= 1 {
        let Some(line) = head.first() else { return };
        let source = single_line(line);
        let cols = if content.body.is_some() {
            framed_title_width(width)
        } else {
            left_frame::body_width(width)
        };
        let budget = left_frame::body_width(width).saturating_sub(2); // "$ "
        let source_cols = display_width(&source);
        let (visible, hint) = if source_cols > budget {
            let hint = " · Ctrl+O";
            let limit = budget.saturating_sub(display_width(hint)).max(1);
            (Cow::Owned(truncate_to_width(&source, limit)), hint)
        } else {
            (source, "")
        };
        let code = renderer.highlight_code(&visible, language);
        if display_width(&content.header) + 2 + source_cols <= cols {
            content.header.insert_str(title_end, &format!("({code})"));
        } else {
            content.command = Some(format!("{DIM}${RESET} {code}{DIM}{hint}{RESET}"));
        }
        return;
    }
    let extra = lines.count();
    let cols = width.saturating_sub(6).max(1);
    let source = head
        .iter()
        .map(|line| truncate_to_width(&single_line(line), cols))
        .collect::<Vec<_>>()
        .join("\n");
    let mut body = String::new();
    for line in renderer.highlight_code(&source, language).lines() {
        let _ = writeln!(body, "{DIM}${RESET} {line}");
    }
    if extra > 0 {
        let _ = writeln!(body, "{DIM}… +{extra} command lines · Ctrl+O{RESET}");
    } else if source != raw.trim_end_matches(['\r', '\n']) {
        let _ = writeln!(body, "{DIM}… Ctrl+O for full command{RESET}");
    }
    body.pop();
    content.command = Some(body);
}
