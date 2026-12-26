//! A bounded view of the next review above the composer. The engine owns
//! pending requests, the question editor owns all choices and answers.
use super::layout::Slot;
use crate::render::styled_text::StyledText;
use crate::render::text_layout::{display_width, single_line, truncate_to_width};
use crate::render::{theme, ColorSupport};
use crossterm::style::{Color, ContentStyle};
use engine_events::{Interaction, InteractionRequest, InteractionSnapshot};
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AttentionSlot {
    #[default]
    Empty,
    Preview {
        label: &'static str,
        action: &'static str,
        subject: Arc<str>,
        total: usize,
    },
    Reviewing {
        position: usize,
        total: usize,
    },
}

impl AttentionSlot {
    #[cold]
    pub(super) fn select(
        snapshot: Option<&InteractionSnapshot>,
        focused: Option<&Interaction>,
    ) -> Self {
        let Some(snapshot) = snapshot else {
            return Self::Empty;
        };
        let Some(first) = snapshot.pending_requests().next() else {
            // Lower-priority views such as a future goal belong here.
            return Self::Empty;
        };
        let total = snapshot.pending_requests().count();
        if let Some(index) = focused.and_then(|current| {
            snapshot
                .pending_requests()
                .position(|r| r.id == current.id && r.revision == current.revision)
        }) {
            return Self::Reviewing {
                position: index + 1,
                total,
            };
        }
        // Match the first request opened by the shortcut, including after resume.
        // Never put a command, its arguments or an entire plan in live chrome.
        let (label, action, subject) = match &first.request {
            InteractionRequest::Permission(p) => {
                ("Tool permission", "review", p.tool_name.as_str())
            }
            InteractionRequest::Question(q) if first.request.is_plan() => (
                "Plan approval required",
                "review",
                q.description
                    .as_ref()
                    .and_then(|doc| plan_subject(doc.as_str()))
                    .unwrap_or("Review the proposed plan"),
            ),
            InteractionRequest::Question(q) => (
                "Question",
                "answer",
                q.fields
                    .first()
                    .map(|field| field.prompt.as_str())
                    .filter(|s| !s.is_empty())
                    .or(q.title.as_deref())
                    .unwrap_or("Review the question"),
            ),
        };
        let bounded = &subject[..subject.floor_char_boundary(1024)];
        let subject = single_line(bounded).replace(['\u{0085}', '\u{2028}', '\u{2029}'], " ");
        Self::Preview {
            label,
            action,
            subject: subject.trim().into(),
            total,
        }
    }

    // Only called on a cache miss for a visible review. Keep formatting
    // out of the composer's per-frame code.
    #[cold]
    pub(super) fn render(&self, width: usize) -> (Slot, Option<Color>) {
        let (body, accent) = theme().review_styles(ColorSupport::detect());
        let mut text = StyledText::default();
        let (full, summary) = match self {
            Self::Empty => unreachable!(),
            Self::Reviewing { position, total } => {
                // The open editor already shows the document and choices.
                let line = if *total == 1 {
                    "Esc back".to_owned()
                } else {
                    fitting(
                        width,
                        [
                            format!("♦ {position} of {total} · Shift+← next · Esc back"),
                            format!("{position}/{total} · Alt+Q next · Esc back"),
                            format!("{position}/{total} Alt+Q Esc"),
                        ],
                    )
                };
                text.push(accent, &line);
                let line = Arc::new(text);
                (line.clone(), line)
            }
            Self::Preview {
                label,
                action,
                subject,
                total,
            } => {
                let progress = if *total > 1 {
                    format!("1 of {total}")
                } else {
                    String::new()
                };
                let heading = format!(" ♦ {label}");
                let compact = fitting(
                    width,
                    [
                        if progress.is_empty() {
                            format!("{heading} · Alt+Q {action}")
                        } else {
                            format!("{heading} · {progress} · Alt+Q {action}")
                        },
                        format!("♦ {total} pending · Alt+Q {action}"),
                        format!("♦ {total} · Alt+Q"),
                    ],
                );
                let mut line = StyledText::default();
                line.push(accent, &compact);
                let summary = Arc::new(line);
                if width >= 40 {
                    text.push(accent, &heading);
                    push_right(&mut text, width, body, &progress);
                    text.push(body, "\n");
                    text.push(
                        body,
                        &format!("   {}", truncate_to_width(subject, width - 4)),
                    );
                    text.push(body, "\n");
                    text.push(accent, " Shift+←");
                    text.push(body, &format!(" to {action}"));
                    push_right(&mut text, width, accent, "Alt+Q");
                } else {
                    text.append(&summary);
                    text.push(
                        body,
                        &format!("\n  {}", truncate_to_width(subject, width - 3)),
                    );
                }
                (Arc::new(text), summary)
            }
        };
        (
            Slot {
                full,
                summary,
                minimum_full_rows: 0,
            },
            body.background_color,
        )
    }
}

fn fitting<const N: usize>(width: usize, lines: [String; N]) -> String {
    lines
        .into_iter()
        .find(|line| display_width(line) <= width)
        .unwrap_or_default()
}

fn push_right(text: &mut StyledText, width: usize, style: ContentStyle, right: &str) {
    let left = text.text.rsplit('\n').next().unwrap_or_default();
    let gap = width.saturating_sub(display_width(left) + display_width(right) + 1);
    if !right.is_empty() && gap >= 2 {
        text.push(style, &" ".repeat(gap));
        text.push(style, right);
    }
}

/// Prefer the task objective. Older documents start with generic sections
/// and often have a top-level heading in the implementation instead.
fn plan_subject(document: &str) -> Option<&str> {
    let mut first = None;
    let mut objective = false;
    for line in document[..document.floor_char_boundary(65_536)]
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(title) = line.strip_prefix("# ") {
            return Some(title);
        }
        if line.starts_with('#') {
            objective = line.eq_ignore_ascii_case("## Objective");
        } else if objective {
            return Some(line);
        } else {
            first.get_or_insert(line);
        }
    }
    first
}
