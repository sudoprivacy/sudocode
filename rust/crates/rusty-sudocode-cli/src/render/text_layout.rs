//! Terminal columns, grapheme boundaries and style-preserving line layout.

use iocraft::width::{grapheme_columns, str_columns};
use std::{borrow::Cow, fmt::Write as _, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

use super::styled_text::StyledText;

fn strip_ansi(input: &str) -> Cow<'_, str> {
    if input.contains('\x1b') {
        Cow::Owned(StyledText::from_ansi(input).text)
    } else {
        Cow::Borrowed(input)
    }
}

/// Keep transient status descriptions on one row and discard terminal controls.
#[inline]
pub(crate) fn single_line(input: &str) -> Cow<'_, str> {
    // Reuse the decoder's fast-path predicate: C0 controls also need removal
    // when there is no ESC byte. Ordinary progress text stays borrowed.
    let plain = StyledText::plain_source(input);
    if plain.contains(['\n', '\r', '\t']) {
        Cow::Owned(plain.replace(['\n', '\r', '\t'], " "))
    } else {
        plain
    }
}

pub(crate) fn display_width(input: &str) -> usize {
    let plain = strip_ansi(input);
    if !plain.contains('\t') {
        return str_columns(&plain);
    }
    plain
        .graphemes(true)
        .fold(0, |col, grapheme| col + grapheme_width(grapheme, col))
}

/// Columns a grapheme takes at `col`, by the terminal's measured rule
/// (`render::grapheme_probe`), the one iocraft's live frame also uses.
fn grapheme_width(grapheme: &str, col: usize) -> usize {
    if grapheme == "\t" {
        8 - col % 8
    } else {
        grapheme_columns(grapheme)
    }
}

/// `text` word-wrapped right of the gutter, each row starting at
/// [`GUTTER_COLS`](crate::render::GUTTER_COLS). A row that already fits keeps
/// its own indentation, so pre-laid-out panels only move into the gutter.
pub(crate) fn wrap_in_gutter(text: &StyledText, width: usize) -> StyledText {
    let mut out = StyledText::default();
    if text.text.is_empty() {
        return out;
    }
    let rows = wrap_words(
        text,
        width.saturating_sub(crate::render::GUTTER_COLS).max(1),
    );
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.plain("\n");
        }
        if !row.text.is_empty() {
            out.plain(crate::render::GUTTER);
            out.append(row);
        }
    }
    out
}

/// Wrap a single logical line. Rows retain complete styles so a frame or
/// response prefix can reset the terminal without losing continuation colors.
/// An indivisible grapheme wider than the entire viewport is kept intact.
pub(crate) fn wrap_line(
    source: &StyledText,
    range: Range<usize>,
    width: usize,
    initial_col: usize,
) -> Vec<(StyledText, usize)> {
    wrap_line_with_indent(source, range, width, initial_col, 0)
}

pub(crate) fn wrap_line_with_indent(
    source: &StyledText,
    range: Range<usize>,
    width: usize,
    initial_col: usize,
    continuation_indent: usize,
) -> Vec<(StyledText, usize)> {
    let width = width.max(1);
    let indent = continuation_indent.min(width.saturating_sub(2));
    let padding = " ".repeat(indent);
    // Most preview rows already fit after Markdown word wrapping. Reuse
    // their span ranges intact, including styles inside a single cluster.
    let unwrapped = &source.text[range.clone()];
    if !unwrapped.contains('\t') {
        let end_col = initial_col + str_columns(unwrapped);
        if end_col <= width {
            return vec![(source.slice(range), end_col)];
        }
    }
    let padding_style = crossterm::style::ContentStyle {
        background_color: source
            .spans(range.clone())
            .next()
            .and_then(|(style, _)| style.background_color),
        ..Default::default()
    };
    let mut rows = Vec::new();
    let mut row = StyledText::default();
    let mut col = initial_col;
    for (offset, grapheme) in source.text[range.clone()].grapheme_indices(true) {
        let start = range.start + offset;
        let cells = grapheme_width(grapheme, col);
        if grapheme == "\t" {
            // Expand even tabs wider than the viewport without overflowing it.
            let (style, _, link) = source.rich_spans(start..start + 1).next().unwrap();
            for _ in 0..cells {
                if col >= width {
                    rows.push((std::mem::take(&mut row), col));
                    row.push(padding_style, &padding);
                    col = indent;
                }
                row.push_link(style, " ", link);
                col += 1;
            }
        } else {
            if col > 0 && col + cells > width {
                rows.push((std::mem::take(&mut row), col));
                row.push(padding_style, &padding);
                col = indent;
            }
            for (style, part, link) in source.rich_spans(start..start + grapheme.len()) {
                row.push_link(style, part, link);
            }
            col += cells;
        }
    }
    rows.push((row, col));
    rows
}

pub(crate) fn wrap_ansi_to_width(input: &str, width: usize) -> Vec<String> {
    wrap_ansi_with_indent(input, width, 0)
}

pub(crate) use super::word_wrap::wrap_words;

/// Wrap styled list content with hanging indentation on continuation rows.
pub(crate) fn wrap_ansi_with_indent(input: &str, width: usize, indent: usize) -> Vec<String> {
    if width == 0 {
        return vec![input.to_string()];
    }
    let source = StyledText::from_ansi(input);
    wrap_line_with_indent(&source, 0..source.text.len(), width, 0, indent)
        .into_iter()
        .map(|(mut row, columns)| {
            let fill = row
                .spans(0..row.text.len())
                .last()
                .and_then(|(style, _)| style.background_color);
            if let Some(background) = fill {
                if columns < width {
                    row.push(
                        crossterm::style::ContentStyle {
                            background_color: Some(background),
                            ..Default::default()
                        },
                        &" ".repeat(width - columns),
                    );
                }
            }
            let mut output = String::new();
            row.write_ansi(0..row.text.len(), &mut output);
            output
        })
        .collect()
}

/// A history line with its background padding erased instead of written.
/// `wrap_ansi_with_indent` pads a background-coloured row to the full width
/// with spaces in that colour. The terminal holds those spaces as text, so
/// when it narrows each such row wraps into blank shaded rows. When a line
/// reaches the terminal's edge (`width`) and ends in spaces that carry one
/// background, the spaces become that background and EL. The terminal
/// paints the same colour to the edge, and erased cells never wrap. This is
/// the rule iocraft applies to a live frame's shaded tail (`erased_tail`),
/// applied here where history leaves scode. Any other line comes back
/// unchanged: one narrower than `width` (EL would colour past it), one laid
/// out for another width, or one with controls other than SGR and links.
pub(crate) fn erase_filled_tail(line: &str, width: usize) -> Cow<'_, str> {
    if !line.contains('\x1b') || !only_styles_and_links(line) {
        return Cow::Borrowed(line);
    }
    let styled = StyledText::from_ansi(line);
    let end = styled.text.len();
    let start = styled.text.trim_end_matches(' ').len();
    if start == end || display_width(&styled.text) != width {
        return Cow::Borrowed(line);
    }
    let mut background = None;
    for (style, _, link) in styled.rich_spans(start..end) {
        let Some(color) = style.background_color else {
            return Cow::Borrowed(line);
        };
        if link.is_some() || background.is_some_and(|other| other != color) {
            return Cow::Borrowed(line);
        }
        background = Some(color);
    }
    let Some(background) = background else {
        return Cow::Borrowed(line);
    };
    let mut erased = String::with_capacity(line.len());
    styled.write_ansi(0..start, &mut erased);
    let _ = write!(
        erased,
        "{}\x1b[K{}",
        crossterm::style::SetBackgroundColor(background),
        super::RESET
    );
    Cow::Owned(erased)
}

/// Whether every control in `line` is SGR or an OSC 8 hyperlink, the only ones
/// a styled row carries. Rewriting any other line could drop its controls.
fn only_styles_and_links(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0x1b => match bytes.get(index + 1) {
                Some(b'[') => {
                    let Some(length) = bytes[index + 2..]
                        .iter()
                        .position(|b| (0x40..=0x7e).contains(b))
                    else {
                        return false;
                    };
                    if bytes[index + 2 + length] != b'm' {
                        return false;
                    }
                    index += length + 3;
                }
                Some(b']') if bytes[index + 2..].starts_with(b"8;") => {
                    let rest = &bytes[index + 2..];
                    let Some(end) = rest.iter().position(|b| *b == 0x07 || *b == 0x1b) else {
                        return false;
                    };
                    index += 2 + end + if rest[end] == 0x07 { 1 } else { 2 };
                }
                _ => return false,
            },
            b'\r' => return false,
            byte if byte < 0x20 && byte != b'\t' => return false,
            _ => index += 1,
        }
    }
    true
}

/// [`wrap_line_with_indent`] for prose: rows end between words. A row ends
/// at its last space that fits, the spaces are dropped, and the next row
/// starts at `continuation_indent` with the following word. A word wider than
/// a whole row is still split between graphemes. Leading indentation is never
/// a break, and a row continuing at `initial_col` cannot move its first word.
pub(crate) fn wrap_words_with_indent(
    source: &StyledText,
    range: Range<usize>,
    width: usize,
    initial_col: usize,
    continuation_indent: usize,
) -> Vec<(StyledText, usize)> {
    let width = width.max(1);
    let indent = continuation_indent.min(width.saturating_sub(2));
    let padding = " ".repeat(indent);
    let graphemes: Vec<(usize, &str)> = source.text[range.clone()]
        .grapheme_indices(true)
        .map(|(offset, grapheme)| (range.start + offset, grapheme))
        .collect();
    let skip_spaces = |mut index: usize| {
        while graphemes
            .get(index)
            .is_some_and(|(_, grapheme)| *grapheme == " ")
        {
            index += 1;
        }
        index
    };
    let mut rows = Vec::new();
    let mut row = StyledText::default();
    // Copy whole runs at row boundaries. A tab is the only grapheme that
    // changes the source bytes, so it also flushes the pending range.
    let mut pending = range.start;
    let mut col = initial_col;
    // Where this row may end: its length and column before the latest run of
    // spaces that follows a word on it, and the index of that run.
    let mut space: Option<(usize, usize, usize)> = None;
    let mut has_word = false;
    // A continuation row holding only its indentation.
    let mut fresh = false;
    let mut index = 0;
    while index < graphemes.len() {
        let (start, grapheme) = graphemes[index];
        let cells = grapheme_width(grapheme, col);
        if col > 0 && col + cells > width && !fresh {
            row.append_range(source, pending..start);
            let next = if let Some((len, end_col, run)) = space.take() {
                row.truncate(len);
                rows.push((std::mem::take(&mut row), end_col));
                Some(skip_spaces(run))
            } else {
                rows.push((std::mem::take(&mut row), col));
                (grapheme == " ").then(|| skip_spaces(index))
            };
            row.push(crossterm::style::ContentStyle::default(), &padding);
            col = indent;
            has_word = false;
            fresh = true;
            pending = start;
            if let Some(next) = next {
                index = next;
                pending = graphemes.get(index).map_or(range.end, |&(pos, _)| pos);
                continue;
            }
        }
        if grapheme == " " {
            let follows_word = has_word && index > 0 && graphemes[index - 1].1 != " ";
            if follows_word {
                space = Some((row.text.len() + (start - pending), col, index));
            }
        } else {
            has_word = true;
        }
        if grapheme == "\t" {
            row.append_range(source, pending..start);
            pending = start + grapheme.len();
            let (style, _, link) = source.rich_spans(start..pending).next().unwrap();
            row.push_link(style, &" ".repeat(cells), link);
        }
        col += cells;
        fresh = false;
        index += 1;
    }
    row.append_range(source, pending..range.end);
    rows.push((row, col));
    rows
}

pub(crate) fn truncate_to_width(input: &str, max_width: usize) -> String {
    if display_width(input) <= max_width {
        return input.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let source = StyledText::from_ansi(input);
    let mut col = 0;
    let mut end = 0;
    for (offset, grapheme) in source.text.grapheme_indices(true) {
        let cells = grapheme_width(grapheme, col);
        if col + cells >= max_width {
            break;
        }
        col += cells;
        end = offset + grapheme.len();
    }
    let mut output = String::new();
    source.write_ansi(0..end, &mut output);
    output.push('…');
    output
}
