//! Live tool and message rows. History owns the full result cards.

use std::fmt::Write as _;

use super::{queued_message, PendingItem};
use crate::cli::format::{pending_tool_row, render_tool_card_with_width, ToolStatus};
use crate::render::{
    activity::ToolActivity, text_layout::truncate_to_width, theme, ColorSupport, DIM, RESET,
};

pub(super) struct PendingView<'a> {
    items: &'a [PendingItem],
    running: usize,
    queued: usize,
    messages: usize,
    first_running: Option<&'a str>,
}

impl<'a> PendingView<'a> {
    pub(super) fn new(items: &'a [PendingItem]) -> Self {
        let mut view = Self {
            items,
            running: 0,
            queued: 0,
            messages: 0,
            first_running: None,
        };
        for item in items {
            match item {
                PendingItem::Input { .. } => view.messages += 1,
                PendingItem::Tool(card) if card.status == ToolStatus::Running => {
                    view.running += 1;
                    view.first_running.get_or_insert(&card.name);
                }
                PendingItem::Tool(_) => view.queued += 1,
            }
        }
        view
    }

    pub(super) fn activity<'b>(&'b self, progress: Option<&'b str>) -> ToolActivity<'b> {
        ToolActivity {
            running: self.running,
            queued: self.queued,
            name: self.first_running,
            progress,
        }
    }

    pub(super) fn summary(&self) -> String {
        let mut summary = self.activity(None).counts();
        if self.messages > 0 {
            if !summary.is_empty() {
                summary.push_str(" · ");
            }
            let noun = if self.messages == 1 {
                "message"
            } else {
                "messages"
            };
            let _ = write!(summary, "{} {noun}", self.messages);
        }
        summary
    }

    /// Reserve message rows first, then running calls, then waiting calls.
    /// Quotas determine visibility only. Even a message between two tools
    /// stays in its original position as the tools start and finish.
    pub(super) fn render(&self, max_lines: usize, width: usize, is_pulse_low: bool) -> String {
        if self.items.is_empty() {
            return String::new();
        }
        let tools = self.running + self.queued;
        let budget = max_lines.saturating_sub(self.messages);
        let visible = if tools > budget {
            budget.saturating_sub(1)
        } else {
            tools
        };
        let mut running = self.running.min(visible);
        let mut queued = visible - running;
        let mut lines = Vec::new();
        for item in self.items {
            match item {
                PendingItem::Input {
                    display, delivery, ..
                } => lines.push(queued_message::render(
                    display,
                    *delivery == engine_events::InputDelivery::Steer,
                    width,
                    ColorSupport::detect(),
                    *theme(),
                )),
                PendingItem::Tool(card) => {
                    let quota = if card.status == ToolStatus::Running {
                        &mut running
                    } else {
                        &mut queued
                    };
                    if *quota == 0 {
                        continue;
                    }
                    *quota -= 1;
                    if tools == 1 {
                        let full = render_tool_card_with_width(
                            &card.content,
                            card.status,
                            width,
                            is_pulse_low,
                        );
                        if full.lines().count() <= budget {
                            lines.push(full);
                            continue;
                        }
                    }
                    lines.push(pending_tool_row(
                        &card.content,
                        card.status,
                        width,
                        is_pulse_low,
                    ));
                }
            }
        }
        let hidden = tools - visible;
        if hidden > 0 {
            let noun = if hidden == 1 { "tool" } else { "tools" };
            lines.push(truncate_to_width(
                &format!("{DIM}… +{hidden} more {noun}{RESET}"),
                width,
            ));
        }
        lines.join("\n")
    }
}
