//! Inspect the session's own tool records. The picker retains only a page of
//! labels and stable references. Closing it releases even those.
use std::{collections::HashMap, fmt::Write as _, sync::Arc};

use runtime::{ContentBlock, Session};
use serde_json::Value;

use super::format::{describe_tool_progress, shell_status, split_hook_feedback, ToolKind};
use super::pager::print_with_pager;
use crate::render::{styled_text::StyledText, text_layout::single_line, BOLD, RESET};
use crate::repl_ui::{OutputSender, QuestionOptionView, QuestionPromptView, UiCommandSender};
use crate::{SessionLifecycle, SlashSelectionHandler};

const PAGE_SIZE: usize = 48;

#[derive(PartialEq)]
struct Key {
    message: Option<String>,
    position: usize,
    block: usize,
    id: String,
}

struct Record<'a> {
    position: usize,
    block: usize,
    message: Option<&'a str>,
    id: &'a str,
    name: &'a str,
    input: &'a str,
    output: &'a str,
    failed: bool,
}

impl Record<'_> {
    fn matches(&self, key: &Key) -> bool {
        self.position == key.position
            && self.block == key.block
            && self.message == key.message.as_deref()
            && self.id == key.id
    }

    fn key(&self) -> Key {
        Key {
            message: self.message.map(str::to_owned),
            position: self.position,
            block: self.block,
            id: self.id.to_owned(),
        }
    }

    fn label(&self) -> String {
        let action = describe_tool_progress(self.name, self.input);
        let name = ToolKind::visible_name(self.name);
        let outcome = if self.failed {
            "Failed · ".into()
        } else if matches!(
            ToolKind::from_name(self.name),
            Some(ToolKind::Bash | ToolKind::PowerShell)
        ) {
            serde_json::from_str(split_hook_feedback(self.output).0)
                .ok()
                .and_then(|output| shell_status(&output))
                .map_or_else(String::new, |status| format!("{} · ", status.label()))
        } else {
            String::new()
        };
        single_line(&format!("{outcome}{name} · {action}")).into_owned()
    }

    fn details(&self, session: &Session) -> String {
        let mut text = format!("{BOLD}{}{RESET}\n", self.label());
        section(&mut text, "Input", self.input);
        let result = session.stored_tool_output(self.output);
        let output = match &result {
            Ok(full) => full.as_ref(),
            Err(_) => {
                text.push_str("\nSaved attachment unavailable. Showing the recorded preview.\n");
                self.output
            }
        };
        let (result, feedback) = split_hook_feedback(output);
        section(&mut text, "Output", result);
        if let Some(feedback) = feedback {
            text.push_str(&StyledText::plain_source(feedback));
        }
        text
    }
}

/// Decode string fields so commands, stdout and source are directly readable.
/// Never send terminal controls from the transcript to an external pager.
fn section(text: &mut String, title: &str, value: &str) {
    let _ = writeln!(text, "\n{BOLD}{title}{RESET}");
    let Ok(Value::Object(fields)) = serde_json::from_str(value) else {
        let _ = writeln!(text, "{}", StyledText::plain_source(value));
        return;
    };
    for (key, value) in fields {
        let _ = writeln!(text, "{}", single_line(&key));
        if key == "structuredPatch" {
            if let Ok(patch) =
                serde_json::from_value::<Vec<runtime::StructuredPatchHunk>>(value.clone())
            {
                for hunk in patch {
                    let _ = writeln!(
                        text,
                        "@@ -{},{} +{},{} @@",
                        hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
                    );
                    for line in hunk.lines {
                        let _ = writeln!(text, "{}", StyledText::plain_source(&line));
                    }
                }
                continue;
            }
        }
        match value {
            Value::String(s) => {
                let _ = writeln!(text, "{}", StyledText::plain_source(&s));
            }
            Value::Object(mut obj) if key == "file" && obj["content"].is_string() => {
                let content = obj.remove("content").unwrap();
                let _ = writeln!(
                    text,
                    "{}\n{}",
                    Value::Object(obj),
                    StyledText::plain_source(content.as_str().unwrap())
                );
            }
            other => {
                let _ = writeln!(text, "{other:#}");
            }
        }
    }
}

/// An ID is scoped to the originating assistant message. Legacy inputs and
/// results pair in transcript order within a single outstanding batch.
fn records(session: &Session) -> Vec<Record<'_>> {
    let mut inputs = HashMap::new();
    let mut records = Vec::new();
    for (position, message) in session.messages().iter().enumerate() {
        for (block, part) in message.blocks.iter().enumerate() {
            match part {
                ContentBlock::ToolUse { id, input, .. } => {
                    inputs.insert(
                        (runtime::session_history::tool_origin(message, id), id),
                        input,
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id: id,
                    tool_name,
                    output,
                    is_error,
                } => {
                    let origin = runtime::session_history::tool_origin(message, id);
                    let input = inputs.remove(&(origin, id)).map_or("", String::as_str);
                    records.push(Record {
                        position,
                        block,
                        message: message.history.as_ref().map(|m| m.id.as_str()),
                        id,
                        name: tool_name,
                        input,
                        output,
                        failed: *is_error,
                    });
                }
                _ => {}
            }
        }
    }
    records
}

pub(crate) struct Inspector {
    pub lifecycle: Arc<dyn SessionLifecycle>,
    pub session_id: String,
    pub filter: String,
}

impl Inspector {
    pub fn open(self, ui: &UiCommandSender, out: &OutputSender) -> Option<SlashSelectionHandler> {
        self.page(ui, out, None)
    }

    fn page(
        self,
        ui: &UiCommandSender,
        out: &OutputSender,
        before: Option<Key>,
    ) -> Option<SlashSelectionHandler> {
        let mut options = Vec::new();
        let mut keys = Vec::new();
        let mut older = false;
        let filter = self.filter.to_lowercase();
        let result = self
            .lifecycle
            .inspect_history(&self.session_id, &mut |session| {
                let list = records(session);
                let mut iter = list.iter().rev();
                if let Some(key) = &before {
                    if !iter.any(|entry| entry.matches(key)) {
                        return;
                    }
                }
                for entry in iter {
                    let label = entry.label();
                    if !filter.is_empty()
                        && !label.to_lowercase().contains(&filter)
                        && !entry.input.to_lowercase().contains(&filter)
                    {
                        continue;
                    }
                    if keys.len() == PAGE_SIZE {
                        older = true;
                        break;
                    }
                    options.push(option(label, keys.len().to_string()));
                    keys.push(entry.key());
                }
            });
        if let Err(error) = result {
            out.println(&error);
            return None;
        }
        if keys.is_empty() {
            out.println("No matching completed tool calls in this session.");
            return None;
        }
        if older {
            options.push(option("Older calls…".into(), "older".into()));
        }
        ui.show_inspector(QuestionPromptView {
            question_id: None,
            presentation: runtime::QuestionPresentation::Question,
            title: None,
            description: None,
            index: 0,
            total: 1,
            prompt: "Tool history · filter this page · Enter view · Esc close".into(),
            options,
            allow_custom_input: false,
            custom_input_hint: None,
            force_fuzzy_select: true,
            back_value: None,
            initial_value: None,
            multi_select: false,
        });
        let ui = ui.clone();
        Some(SlashSelectionHandler(Box::new(move |choice, _, out| {
            if choice == "older" {
                return self.page(&ui, out, keys.pop());
            }
            let key = keys.get(choice.parse::<usize>().ok()?)?;
            let mut details = None;
            let result = self
                .lifecycle
                .inspect_history(&self.session_id, &mut |session| {
                    details = records(session)
                        .iter()
                        .rev()
                        .find(|r| r.matches(key))
                        .map(|r| r.details(session));
                });
            match (result, details) {
                (Err(error), _) => out.println(&error),
                (_, None) => out.println("Tool history changed. Reopen /inspect."),
                (_, Some(text)) => {
                    if let Err(error) = print_with_pager(&text, Some(out)) {
                        out.println(&format!("Could not show tool details: {error}"));
                    }
                }
            }
            None
        })))
    }
}

fn option(label: String, value: String) -> QuestionOptionView {
    QuestionOptionView {
        label,
        value,
        description: None,
        recommended: false,
        is_navigable: false,
    }
}
