//! The single row above the composer. Select a view from the current
//! projection, never store a second copy of a request or its decision here.
use super::layout::ansi_with_style;
use crate::render::{styled_text::StyledText, text_layout::display_width, theme, TextRole};
use engine_events::{InteractionRequest, InteractionSnapshot};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AttentionSlot {
    #[default]
    Empty,
    Reviews {
        plans: usize,
        questions: usize,
        permissions: usize,
    },
}

impl AttentionSlot {
    pub(super) fn select(snapshot: Option<&InteractionSnapshot>) -> Self {
        let (mut plans, mut questions, mut permissions) = (0, 0, 0);
        for item in snapshot
            .into_iter()
            .flat_map(InteractionSnapshot::pending_requests)
        {
            match &item.request {
                InteractionRequest::Permission(_) => permissions += 1,
                request if request.is_plan() => plans += 1,
                InteractionRequest::Question(_) => questions += 1,
            }
        }
        if plans + questions + permissions > 0 {
            return Self::Reviews {
                plans,
                questions,
                permissions,
            };
        }
        // Lower-priority projections (such as a future active goal) belong
        // here, after unanswered requests. An idle slot reserves no rows.
        Self::Empty
    }

    pub(super) fn render(self, width: usize, reviewing: bool) -> Arc<StyledText> {
        let Self::Reviews {
            plans,
            questions,
            permissions,
        } = self
        else {
            return Arc::default();
        };
        let total = plans + questions + permissions;
        let labels = [
            (plans, "plan approval"),
            (questions, "question"),
            (permissions, "permission"),
        ];
        let summary = labels
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, kind)| format!("{n} {kind}{}", if n == 1 { "" } else { "s" }))
            .collect::<Vec<_>>()
            .join(" · ");
        let (keys, short) = if !reviewing {
            ("Shift+← / Alt+Q review", "Alt+Q review")
        } else if total > 1 {
            ("Shift+← next · Esc back", "Alt+Q next")
        } else {
            ("Esc back", "Esc back")
        };
        let line = [
            format!("◇ {summary} · {keys}"),
            format!("◇ {summary} · {short}"),
            format!("{total} pending · {short}"),
            format!("{total} · {}", if reviewing { "Esc back" } else { "Alt+Q" }),
        ]
        .into_iter()
        .find(|line| display_width(line) <= width)
        .unwrap_or_default();
        ansi_with_style(line, theme().style(TextRole::Notice))
    }
}
