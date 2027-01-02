//! Shared scrollback frame layout for tool results and received messages.

use std::{borrow::Cow, fmt::Write as _};

use crossterm::style::Color;

use super::{
    ansi_fg,
    text_layout::{truncate_to_width, wrap_ansi_to_width},
    RESET,
};

pub(crate) fn single_line_header(header: &str) -> Cow<'_, str> {
    if header.contains(['\n', '\r', '\t']) {
        Cow::Owned(header.replace(['\n', '\r', '\t'], " "))
    } else {
        Cow::Borrowed(header)
    }
}

pub(crate) fn header_width(width: usize) -> usize {
    width.saturating_sub(3)
}

pub(crate) fn body_width(width: usize) -> usize {
    width.saturating_sub(2).max(1)
}

/// How a frame's last row ends. Something still in progress stays open with a
/// dashed `╎` ("continues"); a finished block closes with `╰─`. Both are one
/// row, so a block keeps its height when it closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tail {
    Closed,
    Open,
}

/// Exact addresses and delivery metadata must survive narrow terminals.
/// Other calls can clip the title and show the full command in the body.
#[derive(Clone, Copy, Debug)]
pub(crate) enum HeaderLayout {
    Clip,
    Wrap,
}

/// Keep title and body continuations inside the same gutter. There is no
/// right border. Keep every frame stroke at regular weight: some
/// terminal fonts shift bold rounded corners relative to the vertical bar.
pub(crate) fn render<'a>(
    header: &str,
    layout: HeaderLayout,
    bodies: impl IntoIterator<Item = &'a str>,
    width: usize,
    color: Color,
    tail: Tail,
) -> String {
    // Content may leave bold or dim active; the frame owns its font weight.
    let frame = format!("{RESET}{}", ansi_fg(color));
    let header = single_line_header(header);
    let mut out = format!("{frame}╭─{RESET} ");
    let cols = header_width(width);
    match layout {
        HeaderLayout::Clip => out.push_str(&truncate_to_width(&header, cols)),
        HeaderLayout::Wrap => {
            for (index, row) in wrap_ansi_to_width(&header, cols.max(1)).iter().enumerate() {
                if index == 0 {
                    out.push_str(row);
                } else {
                    append_row(&mut out, row, &frame);
                }
            }
        }
    }
    for body in bodies {
        for line in body.split('\n') {
            append_body_line(&mut out, line, width, &frame);
        }
    }
    let tail = match tail {
        Tail::Closed => "╰─",
        Tail::Open => "╎",
    };
    let _ = write!(out, "\n{frame}{tail}{RESET}");
    out
}

/// Pending previews and completed rows must wrap at the same column.
/// In particular, moving a highlighted hunk must not move its background.
pub(crate) fn append_body_line(out: &mut String, line: &str, width: usize, frame: &str) {
    for row in wrap_ansi_to_width(line, body_width(width)) {
        append_row(out, &row, frame);
    }
}

fn append_row(out: &mut String, row: &str, frame: &str) {
    let _ = write!(out, "\n{frame}│{RESET} {row}");
}
