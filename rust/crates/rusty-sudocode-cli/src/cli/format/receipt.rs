//! Durable REPL rows. A completed action is printed immediately. Only the
//! counters survive until the next visible block, never a pending transcript.
use std::{collections::HashSet, fmt::Write as _};

use super::{
    theme, wrap_ansi_to_width, TextRole, ToolCardContent, ToolKind, ToolStatus, DIM, RESET,
};
use crate::render::text_layout::{single_line, truncate_to_width};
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
            if files < group.reads {
                parts.push(format!(
                    "{} reads of {files} file{}",
                    group.reads,
                    if files == 1 { "" } else { "s" }
                ));
            } else {
                parts.push(format!(
                    "{files} file{} read",
                    if files == 1 { "" } else { "s" }
                ));
            }
        }
        if group.searches != 0 {
            parts.push(format!(
                "{} search{}",
                group.searches,
                if group.searches == 1 { "" } else { "es" }
            ));
            if !group.counts_missing {
                parts.push(format!(
                    "{} match{}",
                    group.matches,
                    if group.matches == 1 { "" } else { "es" }
                ));
            }
        }
        Some(format!(
            "    {DIM}{} · Ctrl+O details{RESET}",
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
    let (symbol, role) = if status == ToolStatus::Error {
        ("✗", TextRole::Error)
    } else if shell && (output.get("backgroundTaskId").is_some() || !output.is_object()) {
        ("•", TextRole::Secondary)
    } else {
        ("✓", TextRole::Info)
    };
    let color = theme().fg_seq(role);
    let cols = width.saturating_sub(4).max(1);
    let label = content
        .header
        .strip_prefix("📝 ")
        .or_else(|| content.header.strip_prefix("✏️ "))
        .unwrap_or(&content.header);
    let mut header = label.replace(['\n', '\r', '\t'], " ");
    let mut body = String::new();
    if let Some(script) = &content.command {
        let _ = writeln!(body, "{script}");
    }
    if !shell
        && output
            .as_str()
            .is_some_and(|s| s.starts_with("<persisted-output "))
    {
        let _ = write!(header, " {DIM}· saved output · Ctrl+O{RESET}");
    }
    if matches!(kind, Some(Grep | Glob)) && status == ToolStatus::Ok {
        if let Some(files) = output["filenames"].as_array() {
            // These are returned hits. A search scope is not a record of
            // every file the backend opened.
            for path in files.iter().filter_map(Value::as_str) {
                let _ = writeln!(body, "{}", single_line(path));
            }
        }
        if output["truncated"] == true
            || output["appliedLimit"].is_number()
            || output["appliedOffset"].is_number()
        {
            let _ = write!(header, " {DIM}· windowed{RESET}");
        }
    }
    if let Some(detail) = &content.body {
        body.push_str(detail);
    }
    let mut text = String::new();
    for (n, row) in wrap_ansi_to_width(&header, cols).iter().enumerate() {
        if n == 0 {
            let _ = write!(text, "  {RESET}{color}{symbol}{RESET} {row}");
        } else {
            let _ = write!(text, "\n    {row}");
        }
    }
    for line in body.lines() {
        for row in wrap_ansi_to_width(line, cols) {
            let _ = write!(text, "\n  {RESET}{color}│{RESET} {row}");
        }
    }
    Receipt { text, exploration }
}

/// Keep purpose adjacent to literal source. Bound work before syntax
/// highlighting: long scripts remain available in the inspector.
pub(super) fn command(
    label: &str,
    language: &str,
    input: &Value,
    width: usize,
) -> (String, Option<String>) {
    let raw = super::text(input, "command").unwrap_or_default();
    let label = super::tool_label(label);
    let mut title = if let Some(purpose) = super::text(input, "description") {
        let purpose = truncate_to_width(
            &single_line(purpose.trim()),
            width.saturating_sub(10).max(1),
        );
        format!("{purpose} {DIM}·{RESET} {label}")
    } else {
        label
    };
    let renderer = crate::render::TerminalRenderer::new();
    let mut lines = raw.lines();
    let head: Vec<_> = lines.by_ref().take(4).collect();
    if head.len() <= 1 {
        if !raw.is_empty() {
            let visible = truncate_to_width(&single_line(raw), width.saturating_sub(12).max(8));
            let _ = write!(title, "({})", renderer.highlight_code(&visible, language));
            if visible != raw.trim_end_matches(['\r', '\n']) {
                let _ = write!(title, " {DIM}· Ctrl+O{RESET}");
            }
        }
        return (title, None);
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
    (title, Some(body))
}
