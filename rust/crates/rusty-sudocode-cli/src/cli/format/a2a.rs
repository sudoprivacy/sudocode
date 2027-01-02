//! Presentation only: never replace the tool result persisted or sent to the model.

use serde_json::Value;
use std::fmt::Write as _;

use super::{
    generic_tool_card, text, tool_label, truncate_for_summary, truncate_output_for_display,
    ToolCardContent, ToolStatus, TOOL_OUTPUT_DISPLAY_MAX_CHARS, TOOL_OUTPUT_DISPLAY_MAX_LINES,
};

/// Rows an agent directory card lists before it counts instead.
const AGENT_LIST_DISPLAY_MAX_ROWS: usize = 50;

/// The same sender-supplied summary appears on outgoing and incoming cards.
#[inline]
pub(crate) fn summary_preview(text: &str) -> String {
    format!(
        "Summary: {}",
        truncate_output_for_display(text.trim(), 3, 240)
    )
}

pub(crate) const MESSAGE_PREVIEW_COLS: usize = 512;

/// Incoming and outgoing queue rows prefer the supplied summary, falling
/// back to the first nonempty body line. Never carry styling into live chrome.
pub(crate) fn message_detail(summary: Option<&str>, body: &str) -> Option<String> {
    use crate::render::text_layout::{single_line, truncate_to_width};
    let line = summary
        .into_iter()
        .chain([body])
        .flat_map(str::lines)
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(truncate_to_width(&single_line(line), MESSAGE_PREVIEW_COLS))
}

/// Bound the message body independently of its concise summary and address.
#[inline]
fn message_preview(text: &str) -> String {
    truncate_output_for_display(text.trim(), 6, 960)
}

/// The outcome follows the send ID and recipient. Wrap long lines so the
/// line cap cannot hide it, keeping the usual total display budget.
pub(super) fn send_result_preview(text: &str) -> String {
    super::output_preview(
        text,
        TOOL_OUTPUT_DISPLAY_MAX_LINES,
        TOOL_OUTPUT_DISPLAY_MAX_CHARS,
        TOOL_OUTPUT_DISPLAY_MAX_CHARS,
    )
}

fn earlier_sends(reports: &Value) -> Option<String> {
    let lines = reports
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    Some(send_result_preview(&lines.join("\n")))
}

/// A successful tool call acknowledges durable inbox writes, not receiver activity.
#[inline]
fn send_receipt(target: &str, output: &Value) -> Option<String> {
    if output.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    if target != "*" {
        return Some("Sent to inbox".into());
    }
    let recipients = output.get("recipients")?.as_array()?;
    if recipients.is_empty() {
        return Some("No recipients · no inboxes written".into());
    }
    let names = recipients
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let shown = names
        .iter()
        .take(TOOL_OUTPUT_DISPLAY_MAX_LINES)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let remaining = if names.len() > TOOL_OUTPUT_DISPLAY_MAX_LINES {
        format!(
            " · +{} recipients in session",
            names.len() - TOOL_OUTPUT_DISPLAY_MAX_LINES
        )
    } else {
        String::new()
    };
    Some(format!(
        "Written to {} inboxes: {shown}{remaining}",
        names.len()
    ))
}

pub(super) fn send_card(
    input: &Value,
    output: Option<&Value>,
    status: ToolStatus,
) -> ToolCardContent {
    let Some(target) = text(input, "to") else {
        return generic_tool_card("send", input, output, status);
    };
    let mut header = format!("{} → {target}", tool_label("send"));
    let mut body = Vec::new();
    let summary = text(input, "summary");
    if let Some(summary) = summary {
        body.push(summary_preview(summary));
    }
    if let Some(message) = input.get("message") {
        match message {
            Value::String(text) => body.push(message_preview(text)),
            Value::Object(_) => {
                let Some(kind) = text(message, "type") else {
                    return generic_tool_card("send", input, output, status);
                };
                if !matches!(
                    kind,
                    "shutdown_request" | "shutdown_response" | "plan_approval_response"
                ) {
                    return generic_tool_card("send", input, output, status);
                }
                let mut intent = kind.to_string();
                if matches!(kind, "shutdown_response" | "plan_approval_response") {
                    let approve = message
                        .get("approve")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    intent.push_str(if approve {
                        " · approved"
                    } else {
                        " · rejected"
                    });
                }
                body.push(intent);
                for key in ["reason", "feedback"] {
                    if let Some(text) = text(message, key) {
                        body.push(message_preview(text));
                    }
                }
            }
            _ => return generic_tool_card("send", input, output, status),
        }
    }
    if let Some(output) = output.filter(|_| status != ToolStatus::Error) {
        let Some(receipt) = send_receipt(target, output) else {
            return generic_tool_card("send", input, Some(output), status);
        };
        if target == "*" {
            body.insert(0, receipt);
        } else {
            let _ = write!(header, " · {receipt}");
        }
        if let Some(signaled) = output.get("live_abort_signaled").and_then(Value::as_bool) {
            body.push(
                if signaled {
                    "Local cancellation signaled"
                } else {
                    "Local cancellation not signaled"
                }
                .into(),
            );
        }
        if let Some(id) = text(output, "request_id").or_else(|| {
            input
                .get("message")
                .and_then(|message| text(message, "request_id"))
        }) {
            body.push(format!("Request: {id}"));
        }
        if let Some(reports) = output.get("earlier_queued_sends") {
            let preview = earlier_sends(reports).unwrap_or_else(|| {
                "Unrecognized earlier send results · full result preserved in session".into()
            });
            if !preview.is_empty() {
                body.push(preview);
            }
        }
    }
    let mut card = ToolCardContent::new(header, body.join("\n"));
    if output.is_none() {
        card.pending_detail = message_detail(summary, body.first().map_or("", String::as_str));
    }
    card
}

pub(super) fn agent_list_card(
    input: &Value,
    output: Option<&Value>,
    status: ToolStatus,
) -> ToolCardContent {
    let mut header = tool_label("agent_list");
    if input.get("active_only").and_then(Value::as_bool) == Some(true) {
        header.push_str(" · active only");
    }
    let Some(output) = output else {
        return ToolCardContent::header_only(header);
    };
    let Some(agents) = output.get("agents").and_then(Value::as_array) else {
        return generic_tool_card("agent_list", input, Some(output), status);
    };
    // Unknown shapes retain their generic result instead of silently losing data.
    if agents
        .iter()
        .any(|agent| agent_row_identity(agent).is_none())
    {
        return generic_tool_card("agent_list", input, Some(output), status);
    }
    let _ = write!(header, " · {} agents", agents.len());
    if agents.is_empty() {
        return ToolCardContent::new(header, "No agents found".into());
    }
    let is_active = |agent: &Value| agent.get("active").and_then(Value::as_bool) == Some(true);
    let active = agents.iter().filter(|agent| is_active(agent)).count();
    // A directory that fits is listed whole. A larger one lists the agents
    // that are there to talk to and counts the rest, unless none is active.
    let listed: Vec<&Value> = agents
        .iter()
        .filter(|agent| {
            agents.len() <= AGENT_LIST_DISPLAY_MAX_ROWS || active == 0 || is_active(agent)
        })
        .take(AGENT_LIST_DISPLAY_MAX_ROWS)
        .collect();
    let mut rows = Vec::new();
    for agent in &listed {
        let Some(row) = agent_row(agent) else {
            return generic_tool_card("agent_list", input, Some(output), status);
        };
        rows.push(row);
    }
    let hidden = agents.len() - listed.len();
    let hidden_active = active - listed.iter().filter(|agent| is_active(agent)).count();
    if hidden > 0 {
        let rich_rows = agents.iter().all(|agent| agent.get("kind").is_some());
        rows.push(match hidden_active {
            0 if active > 0 && rich_rows => {
                format!("… +{hidden} inactive agents · full list preserved in session")
            }
            0 => format!("… +{hidden} agents · full list preserved in session"),
            _ => format!(
                "… +{hidden} agents ({hidden_active} active) · full list preserved in session"
            ),
        });
    }
    ToolCardContent::new(header, rows.join("\n"))
}

/// Old saved tool results and the peer navigator use rich rows. New model
/// results contain only a routable name, activity and optional description.
fn agent_row_identity(agent: &Value) -> Option<(&str, &str, &str)> {
    let name = text(agent, "name")?;
    match (agent.get("send_to"), agent.get("kind")) {
        (Some(_), Some(_)) => Some((name, text(agent, "send_to")?, text(agent, "kind")?)),
        (None, None)
            if agent.get("active")?.is_boolean()
                && agent.get("description").is_none_or(Value::is_string)
                && agent
                    .as_object()?
                    .keys()
                    .all(|key| matches!(key.as_str(), "name" | "active" | "description")) =>
        {
            Some((name, name, "agent"))
        }
        _ => None,
    }
}

/// The tool card and peer navigator share directory wording and theme roles.
pub(crate) fn agent_row(agent: &Value) -> Option<String> {
    let (name, address, kind) = agent_row_identity(agent)?;
    let mut row = format!(
        "{kind}  {}{name}{}",
        crate::render::ansi_fg(crate::render::theme().agent_color(address)),
        crate::render::RESET
    );
    if address != name {
        let _ = write!(row, " · send_to={address}");
    }
    if let Some(label) =
        text(agent, "attachment").filter(|label| Some(*label) != text(agent, "description"))
    {
        let _ = write!(row, " · {}", truncate_for_summary(label, 160));
    }
    if let Some(description) = text(agent, "description") {
        let _ = write!(row, " · {}", truncate_for_summary(description, 160));
        if let Some(age) =
            text(agent, "description_updated_at").and_then(runtime::agent_description::relative_age)
        {
            let _ = write!(row, " · updated {age}");
        }
    }
    match (kind, agent.get("active").and_then(Value::as_bool)) {
        ("peer", Some(true)) => row.push_str(" · online"),
        ("peer", None) if agent.get("active").is_some_and(Value::is_null) => {
            row.push_str(" · unknown peer activity");
        }
        ("agent", Some(false)) => row.push_str(" · activity unconfirmed"),
        ("peer", _) => {}
        (_, Some(active)) => row.push_str(if active { " · active" } else { " · inactive" }),
        (_, None) => {}
    }
    for key in ["role", "task_id"] {
        if let Some(value) = text(agent, key).filter(|value| *value != address) {
            let _ = write!(row, " · {key}={}", truncate_for_summary(value, 80));
        }
    }
    Some(row)
}
